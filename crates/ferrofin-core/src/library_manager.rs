//! [`FerrofinLibraryManager`] — the concrete [`LibraryManager`] orchestrator.
//!
//! Port of the object-safe, domain-tree-free subset of
//! `Emby.Server.Implementations.Library.LibraryManager`. The C# manager owns the
//! whole `BaseItem` OOP tree (resolvers, path/sort/named-view logic); those parts
//! live as free functions in [`crate::resolvers`] and [`crate::kinds`]. What
//! remains here is pure orchestration over the persistence seam: every query,
//! count, people, genre/studio/artist, and mutate call delegates to an injected
//! repository trait ([`ItemRepository`], [`ItemCountService`],
//! [`ItemPersistenceService`], [`PeopleRepository`]) rather than touching the
//! pool directly, so the manager stays composition-root agnostic.
//!
//! Port simplifications, all faithful to the trait surface:
//! - `update_items` collapses to `save_items` on the persistence service (the
//!   row upsert is idempotent); the `parent_id` argument is accepted for API
//!   parity but the parent linkage is already carried on each row's
//!   `ParentId` column. `update_items` is the edit's save, so first it does
//!   what `UpdateItemsAsync` and the mapper do to a loaded item: it re-derives
//!   `SortName` (a caller that must keep a key it supplies saves through the
//!   persistence service instead), re-scores the parental rating and re-indexes
//!   the item values.
//! - `delete_item` honors [`DeleteOptions`] in upstream's order: a primary
//!   video's versions first (a missing one deleted, the first remaining one
//!   promoted in its place) or an alternate version's references moved to
//!   its primary, then the item's (and a folder's children's) internal
//!   metadata, then — with `delete_file_location` — its files
//!   (`crate::item_deletion`; the first path's failure stops the delete
//!   with every row in place), then the extracted data, then the rows and
//!   everything the persistence delete takes with them (`ParentId`
//!   descendants, the extras and stacked parts it owns). Unlike upstream,
//!   it first waits for a running refresh of the item (gl-1577).
//! - The `IProgress` scan plumbing is dropped. A scan runs on the scan
//!   queue's own worker task and is cancelled cooperatively, between two
//!   items, through a [`ScanCancel`] (the `CancellationToken`'s role).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use sha2::Digest as _;
use tracing::Instrument as _;

use ferrofin_db::cluster_scan_requests::ScanRequestRecord;
use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::{BaseItemKind, CollectionType};
use ferrofin_model::dto::ItemCounts;
use ferrofin_model::entities::{CollectionTypeOptions, ImageType, MediaStreamType, MetadataField};
use ferrofin_model::querying::{QueryFiltersLegacy, QueryResult};
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    LibraryManager, ScanTarget, ScanTrigger, image_type_allows_multiple,
};
use ferrofin_traits::options::{DeleteOptions, InternalItemsQuery, InternalPeopleQuery};
use ferrofin_traits::persistence::{
    ItemCountService, ItemPersistenceService, ItemRepository, ItemWithCounts, PeopleRepository,
};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};

use crate::ha_claims::{CLAIM_TTL_MS, ClaimWorker};
use crate::library_scan::{LaneRefresh, PriorityLane, ScanCancel, ScanPasses, ScanRun};
use ferrofin_traits::library::ScanProgressSink;

mod user_view_builder;

/// The placeholder item row seeded by the initial migration, which every real
/// item query excludes (the `Uuid` form of
/// [`PLACEHOLDER_ID`](crate::translate_query::PLACEHOLDER_ID),
/// `00000000-0000-0000-0000-000000000001`).
const PLACEHOLDER_ITEM_ID: Uuid = Uuid::from_u128(1);

/// How many items' `ItemValues` one writer transaction of
/// [`FerrofinLibraryManager::update_items`] rewrites, unless the composition
/// root sets another ([`FerrofinLibraryManager::with_item_values_write_chunk`]).
/// Upstream's `UpdateItemsAsync` writes a whole batch in one transaction
/// (`UpdateOrInsertItems`), but its metadata-edit cascades save item by item;
/// `1` writes each item's links in its own transaction as those saves do. The
/// chunk bounds how long a large cascade (a lock over every descendant of a
/// folder) holds the single writer.
pub const DEFAULT_ITEM_VALUES_WRITE_CHUNK: u32 = 500;

/// The concrete library manager.
///
/// Holds cheaply-cloneable `Arc<dyn _>` handles to the four persistence traits it
/// orchestrates. All are injected at the composition root so the same concrete
/// repositories back both this manager and any other consumer.
#[derive(Clone)]
pub struct FerrofinLibraryManager {
    items: Arc<dyn ItemRepository>,
    dashboard_configuration:
        Option<Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>>,
    collections: Arc<
        std::sync::OnceLock<std::sync::Weak<dyn ferrofin_traits::collections::CollectionManager>>,
    >,
    visibility: Option<Arc<crate::item_visibility::ItemVisibility>>,
    virtual_folders: Option<Arc<dyn ferrofin_traits::library::VirtualFolderManager>>,
    counts: Arc<dyn ItemCountService>,
    persistence: Arc<dyn ItemPersistenceService>,
    people: Arc<dyn PeopleRepository>,
    /// The filesystem scanner, set by the composition root. When present,
    /// `queue_library_scan` runs it; `None` (unit tests) keeps it a no-op.
    scanner: Option<Arc<dyn ScanRunner>>,
    /// The single-scan claim and the scans queued behind it. One scan runs
    /// at a time; a request arriving meanwhile queues (coalesced by
    /// [`ScanQueue::enqueue`]) instead of starting a second one — the
    /// library monitor fans a webhook batch into one report per path, and
    /// `/Library/Refresh` can be double-clicked.
    scan_queue: Arc<Mutex<ScanQueue>>,
    /// Bumped whenever a queued scan finishes or the claim is released, so
    /// the callers waiting on a queued scan re-check it.
    scan_progress: Arc<tokio::sync::watch::Sender<u64>>,
    /// The task registry a library change's scan runs through, as the
    /// "Scan Media Library" task (`QueueLibraryScan`). Weak, since that task
    /// holds this manager. Unset (unit tests), the scan goes straight to the
    /// scan queue.
    refresh_task: Arc<std::sync::OnceLock<std::sync::Weak<crate::FerrofinTaskManager>>>,
    /// The scans library changes asked for that no "Scan Media Library" run
    /// has started on yet.
    requested_scans: Arc<Mutex<Vec<ScanTarget>>>,
    /// Held by a version merge or split from its first read to its last
    /// write: each decides from the links it read, and two at once could
    /// leave a version of a version, or a group half split. Upstream has no
    /// such lock.
    version_links: Arc<tokio::sync::Mutex<()>>,
    scan_tracker: Option<crate::scan_progress::ScanProgressTracker>,
    /// Chapter rows, for serving chapter thumbnails. Set by the composition
    /// root; `None` (unit tests) means an item has no chapter images. The
    /// repository (not the `ChapterManager`) is held because the manager is
    /// built on top of this manager — taking it here would be a cycle.
    chapters: Option<Arc<dyn ferrofin_traits::persistence::ChapterRepository>>,
    /// Playlist and collection membership, which a merge re-points from each
    /// merged item to the primary (`RerouteLinkedChildReferencesAsync`). Set
    /// by the composition root; `None` (unit tests) leaves membership as it
    /// is.
    linked_children: Option<Arc<dyn ferrofin_traits::persistence::LinkedChildrenService>>,
    /// The `UserRootFolder` provisioner (`GetUserRootFolder()`), set by the
    /// composition root. `None` (unit tests) falls back to resolving an
    /// already-persisted root row.
    user_root: Option<crate::user_root_folder::UserRootFolderStore>,
    /// The `Year` by-name item provisioner (`GetYear`), set by the composition
    /// root. `None` (unit tests) resolves only persisted `Year` rows.
    years: Option<crate::years::YearStore>,
    /// The `Genre`/`MusicGenre`/`Studio`/`MusicArtist` by-name provisioner
    /// (`CreateItemByName<T>`), set by the composition root. `None` (unit
    /// tests) resolves only persisted rows.
    by_name: Option<crate::by_name_store::ByNameStore>,
    /// The user-view manager whose `GetUserSubView` makes the sub-views a
    /// movies or TV view lists, set by the composition root. `None` (unit
    /// tests) refuses those listings.
    user_views: Option<Arc<crate::FerrofinUserViewManager>>,
    /// The debounced `LibraryChanged` push (`LibraryChangedNotifier`), set by
    /// the composition root. `None` (unit tests) means item writes announce
    /// nothing, which is what every test that does not assert on the push wants.
    changed: Option<Arc<crate::library_changed_notifier::LibraryChangedNotifier>>,
    /// How this database derives an item's id from its path, set by the
    /// composition root ([`FerrofinLibraryManager::with_id_derivation`]): a
    /// stacked video's parts are found by the ids their paths derive to
    /// (`Video.GetAdditionalPartIds`). Unset, it is Jellyfin's derivation
    /// with no program-data path, which is the same for every media path.
    id_derivation: crate::item_type_lookup::IdDerivation,
    /// The server's directories, which a file-deleting delete reads: the
    /// `%AppDataPath%`/`%MetadataPath%` expansion of a stored path (an
    /// adopted collection's or playlist's folder) before its files are
    /// deleted. A file delete is never confined to the library locations —
    /// as upstream, whatever path the item names goes. Set by the
    /// composition root; `None` (unit tests) takes stored paths as they are.
    app_paths: Option<Arc<crate::app_paths::FerrofinServerApplicationPaths>>,
    /// The metadata-folder and extracted-data cleanup `DeleteItem` runs for
    /// every deleted row, shared with the scan's removals. Set by the
    /// composition root; `None` (unit tests) removes neither.
    item_data: Option<Arc<crate::item_data_cleanup::ItemDataCleanup>>,
    /// How many items' `ItemValues` one writer transaction of `update_items`
    /// rewrites; at least 1. [`DEFAULT_ITEM_VALUES_WRITE_CHUNK`] unless set.
    item_values_write_chunk: usize,
    /// The provider manager an item's refresh goes through when no scan
    /// covers the item ([`LibraryManager::queue_item_refresh`]). Set by the
    /// composition root; `None` (unit tests) refuses such a refresh.
    providers: Option<Arc<dyn ferrofin_traits::providers::ProviderManager>>,
    /// The shared scan queue's worker side, on PostgreSQL: a scan runs only
    /// in the pod holding its row (HA-06). `None` on SQLite, whose single
    /// process keeps the local queue alone.
    claims: Option<Arc<ClaimWorker>>,
    /// The files Live TV is writing right now
    /// ([`FerrofinLibraryManager::with_recording_paths`]); `None` (unit tests)
    /// has none.
    recording_paths: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
}

/// `Folder.QueryRecursive`'s post-filter gate (v12.2 Folder.cs:1008-1014): a
/// user's recursive query for box sets and/or playlists only. Their per-user
/// access (shares, open access, owner) lives in the item data, so SQL cannot
/// decide it. Any other query has the playlists the user cannot see excluded
/// by the repository ([`crate::item_visibility::ItemVisibility::hidden_playlists`]).
fn post_filters_containers(query: &InternalItemsQuery) -> bool {
    query.user.is_some()
        && !query.include_item_types.is_empty()
        && query
            .include_item_types
            .iter()
            .all(|kind| matches!(kind, BaseItemKind::BoxSet | BaseItemKind::Playlist))
}

/// Port of Folder.CollapseBoxSetItems / AllowBoxSetCollapsing, not HasFilters:
/// only the upstream allow-list disables this display transformation.
fn folder_should_collapse(query: &InternalItemsQuery, movies: bool, shows: bool) -> bool {
    if matches!(
        query.parent_type,
        Some(
            BaseItemKind::BoxSet
                | BaseItemKind::Season
                | BaseItemKind::MusicAlbum
                | BaseItemKind::MusicArtist
        )
    ) {
        return false;
    }
    if !folder_allows_collapsing(query) {
        return false;
    }
    if let Some(explicit) = query.collapse_box_set_items {
        return explicit;
    }
    let has_movies = query.include_item_types.is_empty()
        || query.include_item_types.contains(&BaseItemKind::Movie);
    let has_shows = query.include_item_types.is_empty()
        || query.include_item_types.contains(&BaseItemKind::Series);
    if query.user.is_some() {
        (has_movies && movies) || (has_shows && shows)
    } else {
        has_movies || has_shows
    }
}

fn folder_allows_collapsing(query: &InternalItemsQuery) -> bool {
    [
        query.is_favorite,
        query.is_favorite_or_liked,
        query.is_liked,
        query.is_played,
        query.is_resumable,
        query.is_folder,
        query.has_imdb_id,
        query.has_official_rating,
        query.has_overview,
        query.has_parental_rating,
        query.has_special_feature,
        query.has_subtitles,
        query.has_theme_song,
        query.has_theme_video,
        query.has_tmdb_id,
        query.has_trailer,
        query.is_3d,
        query.is_4k,
        query.is_hd,
        query.is_locked,
        query.is_place_holder,
    ]
    .iter()
    .all(Option::is_none)
        && query.genres.is_empty()
        && query.genre_ids.is_empty()
        && query.image_types.is_empty()
        && query.person_ids.is_empty()
        && query.item_ids.is_empty()
        && query.studio_ids.is_empty()
        && query.video_types.is_empty()
        && query.years.is_empty()
        && query.tags.is_empty()
        && query.official_ratings.is_empty()
        && query
            .person
            .as_ref()
            .is_none_or(|person| person.trim().is_empty())
        && query.min_index_number.is_none()
        && !query.order_by.iter().any(|(order, _)| {
            matches!(
                order,
                ferrofin_model::live_tv::ItemSortBy::CommunityRating
                    | ferrofin_model::live_tv::ItemSortBy::CriticRating
                    | ferrofin_model::live_tv::ItemSortBy::Runtime
            )
        })
}

fn folder_name_matches(item: &BaseItemEntity, query: &InternalItemsQuery) -> bool {
    use crate::item_repository::{folder_ordinal_compare, folder_sort_name};
    use ferrofin_util::string_extensions::ordinal_ignore_case_key;
    let sort = folder_sort_name(item);
    query
        .name_starts_with
        .as_ref()
        .filter(|value| !value.trim().is_empty())
        .is_none_or(|prefix| {
            ordinal_ignore_case_key(&sort).starts_with(&ordinal_ignore_case_key(prefix))
        })
        && query
            .name_starts_with_or_greater
            .as_ref()
            .filter(|value| !value.trim().is_empty())
            .is_none_or(|bound| !folder_ordinal_compare(Some(&sort), Some(bound)).is_lt())
        && query
            .name_less_than
            .as_ref()
            .filter(|value| !value.trim().is_empty())
            .is_none_or(|bound| folder_ordinal_compare(Some(&sort), Some(bound)).is_lt())
}

/// `Season.GetEpisodes`, shared with the provider manager's season refresh.
pub(crate) use ferrofin_providers::season_episodes::{
    season_episode_rows, season_series_column, series_season_episode_rows,
};

/// One scan request: what it covers, the options its items refresh with,
/// and why it was made.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ScanRequest {
    /// The libraries, library or paths it covers.
    scope: ScanTarget,
    /// The refresh options every item in scope refreshes with.
    options: MetadataRefreshOptions,
    /// The options for the ancestors a path-scoped scan carries along for
    /// context: the defaults for the library monitor's refresh, `None`/`None`
    /// for a folder refresh (upstream validates a folder's subtree and never
    /// refreshes the folders above it).
    ancestors: MetadataRefreshOptions,
    /// Why it runs: its `library_scan` span's `trigger`, and the label of the
    /// scan metrics it records.
    trigger: ScanTrigger,
    /// Its closing passes: the whole library's for library validation, only
    /// the touched items' for a refresh over the API.
    passes: ScanPasses,
    /// It waits in the priority lane: an item refresh a caller is waiting
    /// for, or a folder's, which runs ahead of every queued scan and inside a
    /// running one.
    priority: bool,
    /// It is a folder's refresh in the priority lane that no user waits for
    /// (all but an Identify's), which only a plain library validation serves,
    /// and only where the folder can be left to it
    /// ([`PriorityLane::next_folder`]).
    folder: bool,
    /// It is the `AggregateFolder`'s refresh, which reaches the root's own
    /// image and its `PlaylistsFolder`'s playlists too; the user root's, the
    /// same [`ScanTarget::All`], does not ([`ScanRun::aggregate`]).
    aggregate: bool,
}

impl ScanRequest {
    /// A request refreshing with the `MetadataRefreshOptions` constructor
    /// defaults — every trigger but a refresh over the API.
    fn defaults(trigger: ScanTrigger, scope: ScanTarget) -> Self {
        Self {
            scope,
            options: MetadataRefreshOptions::default(),
            ancestors: MetadataRefreshOptions::default(),
            trigger,
            passes: ScanPasses::Library,
            priority: false,
            folder: false,
            aggregate: false,
        }
    }

    /// A library's or the root's `POST /Items/{itemId}/Refresh`, which queues
    /// like a scan, and what every refresh over the API shares.
    fn folder_refresh(scope: ScanTarget, options: MetadataRefreshOptions) -> Self {
        Self {
            scope,
            options,
            ancestors: MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::None,
                image_refresh_mode: MetadataRefreshMode::None,
                ..MetadataRefreshOptions::default()
            },
            // A request over the API (`LOGGING.md`'s trigger vocabulary).
            trigger: ScanTrigger::Api,
            // `RefreshItem` runs no post-scan task.
            passes: ScanPasses::Touched,
            priority: false,
            folder: false,
            aggregate: false,
        }
    }

    /// An item refresh a caller waits on or expects promptly — a file
    /// item's `POST /Items/{itemId}/Refresh`, an Identify's Apply, the
    /// refresh after a subtitle or lyric change: upstream's provider refresh
    /// queue, which runs alongside library validation, not behind it.
    fn item_refresh(scope: ScanTarget, options: MetadataRefreshOptions) -> Self {
        Self {
            priority: true,
            ..Self::folder_refresh(scope, options)
        }
    }

    /// The library monitor's settled change batch — the disk watcher's or
    /// the *arr webhooks' (`trigger`): `FileRefresher`'s `ChangedExternally`
    /// refresh (`FileRefresher.cs:135-208`, `BaseItem.cs:2275-2278`), the
    /// default options for the item each changed path refreshes, nothing for
    /// the folders above it (a refresh never touches them), and no post-scan
    /// task (`ProviderManager.RefreshItem` runs none).
    fn changed(paths: Vec<String>, trigger: ScanTrigger) -> Self {
        Self {
            scope: ScanTarget::Changed(paths),
            options: MetadataRefreshOptions::default(),
            ancestors: MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::None,
                image_refresh_mode: MetadataRefreshMode::None,
                ..MetadataRefreshOptions::default()
            },
            trigger,
            passes: ScanPasses::Touched,
            priority: false,
            folder: false,
            aggregate: false,
        }
    }

    /// Whether this queued request does everything `other` asks for, so
    /// `other` may join it: the same options (a replace never widens, a
    /// default never swallows one) in the same lane, over a scope that
    /// covers `other`'s — a full scan any, a library or artist scan an
    /// identical one — with closing passes that include `other`'s (the
    /// library's include the touched items'). A scan narrower than a
    /// library must also treat the folders it carries for context alike; a
    /// library's validation refreshes every item with its options, so a
    /// full scan covers a path-scoped request's context folders too. Only
    /// the `AggregateFolder`'s refresh covers another of its own, which does
    /// more than the user root's (`aggregate`).
    fn covers(&self, other: &Self) -> bool {
        let scope = match (&self.scope, &other.scope) {
            (ScanTarget::All, _) => true,
            (ScanTarget::Library(queued), ScanTarget::Library(new)) => queued == new,
            (queued @ ScanTarget::Artist { .. }, new @ ScanTarget::Artist { .. }) => queued == new,
            _ => false,
        };
        let whole_libraries = matches!(self.scope, ScanTarget::All | ScanTarget::Library(_));
        scope
            && self.options == other.options
            && self.priority == other.priority
            && (self.passes == other.passes || self.passes == ScanPasses::Library)
            && (whole_libraries || self.ancestors == other.ancestors)
            && (self.aggregate || !other.aggregate)
    }

    /// Whether this is a full library validation — upstream's
    /// `ValidateMediaLibraryInternal`, the span its `IsScanRunning` covers:
    /// every library, with the library's closing passes. A refresh of the
    /// root folder over the API covers every library too, but it is
    /// `ProviderManager.RefreshItem` upstream, not a validation.
    fn is_library_validation(&self) -> bool {
        self.scope == ScanTarget::All && self.passes == ScanPasses::Library
    }

    /// Whether two requests refresh alike, so that one may cover the other.
    fn refreshes_like(&self, other: &Self) -> bool {
        self.options == other.options
            && self.ancestors == other.ancestors
            && self.passes == other.passes
            && self.priority == other.priority
            && self.aggregate == other.aggregate
    }
}

impl ScanRequest {
    /// The shared scan queue row this request runs as: its coalescing key,
    /// target kind and target id.
    ///
    /// The key names the scope *and* how the run refreshes it, so two pods
    /// coalesce exactly when running either request would do the same work
    /// (the local queue's [`ScanQueue::enqueue`] rule) — a "replace all
    /// metadata" never vanishes behind a default scan of the same library.
    /// The refresh options are hashed rather than stored: the row's
    /// `TargetId` is the scope, and the key only has to be equal for equal
    /// requests.
    fn claim_row(&self) -> (String, String, Option<String>) {
        let (kind, target_id) = match &self.scope {
            ScanTarget::All => ("all", None),
            ScanTarget::Library(id) => ("library", Some(id.to_string())),
            ScanTarget::Paths(paths) => ("paths", Some(path_list(paths))),
            ScanTarget::Changed(paths) => ("changed", Some(path_list(paths))),
            ScanTarget::Items(paths) => ("items", Some(path_list(paths))),
            ScanTarget::Artist { id, path, folders } => (
                "artist",
                Some(format!(
                    "{id}:{}",
                    serde_json::to_string(&(path, folders)).unwrap_or_default()
                )),
            ),
        };
        let mut digest = sha2::Sha256::new();
        for value in [
            format!("{:?}", self.options),
            format!("{:?}", self.ancestors),
            format!("{:?}", self.passes),
            self.aggregate.to_string(),
        ] {
            digest.update(value.as_bytes());
            digest.update([0]);
        }
        let fingerprint: String = {
            let digest = digest.finalize();
            let mut hex = String::with_capacity(digest.len() * 2);
            for byte in digest {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
            }
            hex
        };
        let key = format!(
            "{kind}:{}:{fingerprint}",
            target_id.as_deref().unwrap_or_default()
        );
        (key, kind.to_owned(), target_id)
    }

    /// Rebuilds a queued request from its shared row: the stored payload when
    /// present, or the default request for the row's target when an older row
    /// has none.
    fn from_claim_record(record: &ScanRequestRecord) -> Option<Self> {
        if let Some(payload) = &record.payload
            && let Ok(request) = serde_json::from_str::<Self>(payload)
        {
            return Some(request);
        }
        let target_id = record.target_id.as_deref();
        let scope = match record.target_kind.as_str() {
            "all" => ScanTarget::All,
            "library" => ScanTarget::Library(Uuid::parse_str(target_id?).ok()?),
            "paths" => ScanTarget::Paths(serde_json::from_str(target_id?).ok()?),
            "changed" => ScanTarget::Changed(serde_json::from_str(target_id?).ok()?),
            "items" => ScanTarget::Items(serde_json::from_str(target_id?).ok()?),
            "artist" => {
                let (id, rest) = target_id?.split_once(':')?;
                let (path, folders) =
                    serde_json::from_str::<(Option<String>, Vec<String>)>(rest).ok()?;
                ScanTarget::Artist {
                    id: Uuid::parse_str(id).ok()?,
                    path,
                    folders,
                }
            }
            _ => return None,
        };
        Some(Self::defaults(ScanTrigger::Api, scope))
    }
}

/// Who waits for a scan, queued or running.
#[derive(Debug, Default)]
struct Waiters {
    /// The tickets of the callers waiting for it.
    tickets: Vec<u64>,
    /// The requests nobody waits for (the fire-and-forget entry points: the
    /// API's refreshes, the watcher) — never withdrawn.
    detached: usize,
}

impl Waiters {
    /// Adds a request: its caller's ticket, or a detached one.
    fn add(&mut self, ticket: Option<u64>) {
        match ticket {
            Some(ticket) => self.tickets.push(ticket),
            None => self.detached += 1,
        }
    }

    /// Takes over another scan's waiters (the scan covering it runs for
    /// them).
    fn absorb(&mut self, other: Self) {
        self.tickets.extend(other.tickets);
        self.detached += other.detached;
    }

    /// Nobody wants the scan any more.
    fn is_empty(&self) -> bool {
        self.tickets.is_empty() && self.detached == 0
    }
}

/// A scan waiting its turn.
#[derive(Debug)]
struct PendingScan {
    /// What it will run.
    request: ScanRequest,
    /// Who waits for it.
    waiters: Waiters,
}

/// A priority-lane refresh a running scan is serving.
#[derive(Debug)]
struct ServingRefresh {
    /// What it runs (back to the lane if the worker dies under it).
    request: ScanRequest,
    /// Who waits for it.
    waiters: Waiters,
    /// Stops it.
    cancel: ScanCancel,
}

/// The scan being run.
#[derive(Debug)]
struct RunningScan {
    /// Who waits for it.
    waiters: Waiters,
    /// Stops it between two items once nobody wants it any more.
    cancel: ScanCancel,
    /// It is a full library validation ([`ScanRequest::is_library_validation`]),
    /// what `is_scan_running` reports.
    validation: bool,
}

/// How a scan a caller waited for ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScanResult {
    /// It ran to the end.
    Completed,
    /// It was cancelled and stopped early (or never ran: the server is
    /// shutting down).
    Stopped,
    /// It failed, or panicked; the message says why.
    Failed(String),
}

impl ScanResult {
    /// The `result` label of the scan metrics.
    fn metric_end(&self) -> crate::scan_metrics::ScanEnd {
        match self {
            Self::Completed => crate::scan_metrics::ScanEnd::Completed,
            Self::Stopped => crate::scan_metrics::ScanEnd::Stopped,
            Self::Failed(_) => crate::scan_metrics::ScanEnd::Failed,
        }
    }
}

/// The scan queue: at most one scan runs at a time, on the queue's own
/// worker task, and the requests that arrive meanwhile wait their turn.
#[derive(Default)]
struct ScanQueue {
    /// A worker task is draining the queue.
    worker: bool,
    /// The host is shutting down: no scan is queued any more.
    closed: bool,
    /// The scan the worker is running.
    running: Option<RunningScan>,
    /// The requests waiting their turn, in the order they run.
    pending: VecDeque<PendingScan>,
    /// The priority lane: item and folder refreshes that run ahead of
    /// `pending` and, while a scan runs, inside it ([`PriorityLane`]).
    lane: VecDeque<PendingScan>,
    /// The lane refreshes a running scan is serving, by key.
    serving: HashMap<u64, ServingRefresh>,
    /// The key of the next lane refresh served.
    next_lane_key: u64,
    /// The next ticket to hand a waiting caller.
    next_ticket: u64,
    /// How the scans of the tickets not yet collected by their callers
    /// ended.
    finished: HashMap<u64, ScanResult>,
    /// Where a waiting caller wants its scan's progress reported.
    sinks: HashMap<u64, ScanProgressSink>,
    /// The items edited outside the scans (a metadata edit) while one runs,
    /// for it to read again before it reaches them ([`PriorityLane::edited`]).
    edited: Vec<Uuid>,
    /// How many edits were recorded, ever: the marks
    /// [`PriorityLane::edited_since`] compares against.
    edit_count: u64,
    /// The running scan's edited items, each with the count its last edit
    /// took, for the walk's check before it saves one
    /// ([`PriorityLane::edited_since`]).
    last_edits: HashMap<Uuid, u64>,
    /// The worker's task, for a test to simulate it dying.
    #[cfg(test)]
    worker_task: Option<tokio::task::AbortHandle>,
}

impl std::fmt::Debug for ScanQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanQueue")
            .field("worker", &self.worker)
            .field("closed", &self.closed)
            .field("running", &self.running)
            .field("pending", &self.pending)
            .field("lane", &self.lane)
            .field("serving", &self.serving)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl ScanQueue {
    /// Queues `request` and returns the ticket its caller waits on (`None`
    /// for a request nobody waits for). A request coalesces only with a
    /// queued one that does everything it asks ([`ScanRequest::covers`]),
    /// or that refreshes alike ([`ScanRequest::refreshes_like`]) when their
    /// paths union, so no request ever runs with another's options — a
    /// "Replace all metadata" on one library never widens to every library,
    /// and a default scan never swallows it:
    ///
    /// - a full scan covers a queued library, path, changed-path or artist
    ///   scan: it takes the place of the earliest one and the waiters of all
    ///   of them;
    /// - a library, path, changed-path or artist scan joins a queued full
    ///   scan (which will see its files), and a library or artist scan an
    ///   identical queued one;
    /// - folder path scans outside the priority lane union their paths, and
    ///   so do the library monitor's changed-path scans — never with each
    ///   other. A watcher
    ///   batch and a webhook batch join like any two (the trigger is a label
    ///   only); the joined scan keeps the queued request's trigger;
    /// - a library scan never becomes a full one, and path scans never join
    ///   a library scan: a watcher or webhook report queued behind a
    ///   library scan runs after it, scoped (by then its item is current,
    ///   so it is nearly free).
    ///
    /// Everything else queues after what is already there. The running scan
    /// is never joined: it may already be past the files a new request is
    /// about, so a report that arrives while a scan runs queues a scoped
    /// rerun behind it.
    fn enqueue(&mut self, request: ScanRequest, waiting: bool) -> Option<u64> {
        let ticket = waiting.then(|| {
            let ticket = self.next_ticket;
            self.next_ticket += 1;
            ticket
        });
        // The priority lane keeps its own order; an identical refresh
        // already waiting there runs once for both.
        if request.priority {
            if let Some(pending) = self.lane.iter_mut().find(|p| p.request == request) {
                pending.waiters.add(ticket);
            } else {
                let mut waiters = Waiters::default();
                waiters.add(ticket);
                self.lane.push_back(PendingScan { request, waiters });
            }
            return ticket;
        }
        // A queued scan that already covers this request: a full scan covers
        // anything, a library or artist scan an identical one.
        if let Some(pending) = self.pending.iter_mut().find(|p| p.request.covers(&request)) {
            pending.waiters.add(ticket);
            return ticket;
        }
        let mut waiters = Waiters::default();
        waiters.add(ticket);
        match request.scope {
            ScanTarget::All => {
                // Covers every queued scan that refreshes alike: it takes the
                // earliest one's place and all their waiters.
                let mut at = None;
                let mut kept = VecDeque::with_capacity(self.pending.len() + 1);
                for pending in self.pending.drain(..) {
                    if request.covers(&pending.request) {
                        at.get_or_insert(kept.len());
                        waiters.absorb(pending.waiters);
                    } else {
                        kept.push_back(pending);
                    }
                }
                let at = at.unwrap_or(kept.len());
                kept.insert(at, PendingScan { request, waiters });
                self.pending = kept;
            }
            ScanTarget::Paths(ref paths) | ScanTarget::Changed(ref paths) => {
                let same_kind = |queued: &ScanTarget| {
                    std::mem::discriminant(queued) == std::mem::discriminant(&request.scope)
                };
                if let Some(pending) = self
                    .pending
                    .iter_mut()
                    .find(|p| p.request.refreshes_like(&request) && same_kind(&p.request.scope))
                {
                    if let ScanTarget::Paths(queued) | ScanTarget::Changed(queued) =
                        &mut pending.request.scope
                    {
                        let mut known: std::collections::HashSet<String> =
                            queued.iter().cloned().collect();
                        for path in paths {
                            if known.insert(path.clone()) {
                                queued.push(path.clone());
                            }
                        }
                    }
                    pending.waiters.absorb(waiters);
                } else {
                    self.pending.push_back(PendingScan { request, waiters });
                }
            }
            ScanTarget::Library(_) | ScanTarget::Artist { .. } | ScanTarget::Items(_) => {
                self.pending.push_back(PendingScan { request, waiters });
            }
        }
        ticket
    }

    /// Withdraws a caller that stopped waiting (it returned, or its task was
    /// cancelled). A queued scan nobody wants any more is dropped — a
    /// cancelled request does not run — and a running one is told to stop
    /// (`CancelIfRunningAndQueue` cancelling the running validation's
    /// token). A scan another caller still waits for, or that a
    /// fire-and-forget request queued, runs on.
    fn withdraw(&mut self, ticket: u64) {
        self.finished.remove(&ticket);
        self.sinks.remove(&ticket);
        for pending in self.pending.iter_mut().chain(self.lane.iter_mut()) {
            pending.waiters.tickets.retain(|t| *t != ticket);
        }
        self.pending.retain(|pending| !pending.waiters.is_empty());
        self.lane.retain(|pending| !pending.waiters.is_empty());
        for serving in self.serving.values_mut() {
            if serving.waiters.tickets.contains(&ticket) {
                serving.waiters.tickets.retain(|t| *t != ticket);
                if serving.waiters.is_empty() {
                    serving.cancel.cancel();
                }
            }
        }
        if let Some(running) = &mut self.running
            && running.waiters.tickets.contains(&ticket)
        {
            running.waiters.tickets.retain(|t| *t != ticket);
            if running.waiters.is_empty() {
                running.cancel.cancel();
            }
        }
    }

    /// Records that `ids` were just edited outside the scans, for the
    /// running scan to read again ([`PriorityLane::edited`]). Nothing while
    /// no scan runs: the next one reads every row afresh.
    fn record_edited(&mut self, ids: impl IntoIterator<Item = Uuid>) {
        if self.running.is_some() {
            for id in ids {
                self.edit_count += 1;
                self.edited.push(id);
                self.last_edits.insert(id, self.edit_count);
            }
        }
    }

    /// Records how the running scan ended, for its waiters.
    fn finish_running(&mut self, result: &ScanResult) {
        // The next scan reads every row afresh.
        self.edited.clear();
        self.last_edits.clear();
        if let Some(done) = self.running.take() {
            for ticket in done.waiters.tickets {
                self.sinks.remove(&ticket);
                self.finished.insert(ticket, result.clone());
            }
        }
    }

    /// Settles as failed every lane refresh still marked as being served —
    /// the scan serving it ended without handing it back (it panicked or was
    /// aborted), and nobody else will.
    fn fail_serving(&mut self) {
        let lost: Vec<ServingRefresh> = self.serving.drain().map(|(_, s)| s).collect();
        for refresh in lost {
            refresh.cancel.cancel();
            for ticket in refresh.waiters.tickets {
                self.sinks.remove(&ticket);
                self.finished.insert(
                    ticket,
                    ScanResult::Failed(
                        "the scan serving this item refresh ended before it finished".to_owned(),
                    ),
                );
            }
        }
    }

    /// Whether `ticket`'s request is still waiting its turn.
    fn is_queued(&self, ticket: u64) -> bool {
        self.pending
            .iter()
            .chain(self.lane.iter())
            .any(|p| p.waiters.tickets.contains(&ticket))
    }

    /// Reports `percent` to the running scan's waiting callers.
    fn report(&self, percent: f64) {
        let Some(running) = &self.running else {
            return;
        };
        for ticket in &running.waiters.tickets {
            if let Some(sink) = self.sinks.get(ticket) {
                sink(percent);
            }
        }
    }
}

/// Locks the scan queue, recovering it from a panic elsewhere: every update
/// under the lock is a few field writes, so a poisoned guard still holds a
/// consistent queue.
fn lock_queue(queue: &Mutex<ScanQueue>) -> std::sync::MutexGuard<'_, ScanQueue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_requested(scans: &Mutex<Vec<ScanTarget>>) -> std::sync::MutexGuard<'_, Vec<ScanTarget>> {
    scans.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the manager runs a scan on: the [`LibraryScanner`] in production,
/// a controllable stand-in in tests.
///
/// [`LibraryScanner`]: crate::library_scan::LibraryScanner
#[async_trait]
pub(crate) trait ScanRunner: Send + Sync {
    /// Scans `scope` as `run` says.
    async fn run(
        &self,
        scope: &ScanTarget,
        run: ScanRun<'_>,
    ) -> Result<crate::library_scan::ScanOutcome, ServiceError>;
}

#[async_trait]
impl ScanRunner for crate::library_scan::LibraryScanner {
    async fn run(
        &self,
        scope: &ScanTarget,
        run: ScanRun<'_>,
    ) -> Result<crate::library_scan::ScanOutcome, ServiceError> {
        // Boxed: the scan future is ~16 KB — a whole pass over the planner
        // lives in it (`clippy::large_futures`).
        Box::pin(self.scan_target(scope, run)).await
    }
}

/// The scope's kind, for the scan log lines.
fn scope_label(scope: &ScanTarget) -> &'static str {
    match scope {
        ScanTarget::All => "all",
        ScanTarget::Library(_) => "library",
        ScanTarget::Paths(_) => "paths",
        ScanTarget::Changed(_) => "changed",
        ScanTarget::Items(_) => "items",
        ScanTarget::Artist { .. } => "artist",
    }
}

/// A path list as one text key: JSON, so no path can run into the next.
fn path_list(paths: &[String]) -> String {
    serde_json::to_string(paths).unwrap_or_default()
}

/// The queue's worker: it runs the queued scans one at a time, each on a
/// task of its own, until the queue is empty.
///
/// On PostgreSQL it also drains the shared scan queue: any pending row (a
/// crashed owner's reset row, or another pod's request) is claimed and rebuilt
/// from its stored payload, so crash recovery needs no matching local request.
/// The priority lane stays local: item refreshes are served by whichever pod
/// runs them, and never coalesce into the shared queue.
struct ScanWorker {
    runner: Arc<dyn ScanRunner>,
    queue: Arc<Mutex<ScanQueue>>,
    progress: Arc<tokio::sync::watch::Sender<u64>>,
    /// The shared queue's worker side, on PostgreSQL.
    claims: Option<Arc<ClaimWorker>>,
}

/// The terminal result a shared scan row's status stands for.
fn terminal_scan_result(status: &str, result: Option<String>) -> ScanResult {
    match status {
        "cancelled" => ScanResult::Stopped,
        "failed" => ScanResult::Failed(result.unwrap_or_default()),
        _ => ScanResult::Completed,
    }
}

/// What claiming a local request's shared row produced.
enum ClaimedScan {
    /// This pod owns the row and runs the scan.
    Run(Box<HeldScan>),
    /// Another pod owns the row; this is its terminal outcome.
    Finished(ScanResult),
}

impl ScanWorker {
    /// Drains the queue, then stands down. Runs inside the `library_scan`
    /// span of the request that started it.
    #[allow(clippy::too_many_lines)]
    async fn drain(self) {
        let mut release = WorkerRelease {
            queue: Arc::clone(&self.queue),
            progress: Arc::clone(&self.progress),
            request: None,
            scan_task: None,
            done: false,
        };
        let started = std::time::Instant::now();
        // `ferrofin_library_scan_in_progress` while the queue drains.
        let _in_progress = crate::scan_metrics::ScanInProgress::enter();
        tracing::info!("library scan started");
        // Crashed owners' running rows go back to pending, and finished rows
        // past retention are pruned before this drain reads the shared queue.
        if let Some(claims) = &self.claims {
            match claims.reset_expired_scans().await {
                Ok(0) => {}
                Ok(reset) => {
                    tracing::info!(reset, "library scan: returned expired scans to the queue");
                }
                Err(error) => {
                    tracing::warn!(%error, "library scan: resetting expired scans failed");
                }
            }
            match claims.prune_finished_scans().await {
                Ok(0) => {}
                Ok(pruned) => {
                    tracing::info!(pruned, "library scan: pruned finished shared scans");
                }
                Err(error) => {
                    tracing::warn!(%error, "library scan: pruning finished shared scans failed");
                }
            }
        }
        let mut total = crate::library_scan::ScanOutcome::default();
        loop {
            // A shared pending row (a crashed scan, or another pod's queued
            // request) is claimed first on PostgreSQL, without needing a
            // matching local request.
            let mut job = None;
            if let Some(claims) = &self.claims {
                match Self::claim_arbitrary(claims).await {
                    Ok(Some((request, held))) => {
                        let cancel = ScanCancel::new();
                        {
                            let mut queue = lock_queue(&self.queue);
                            queue.running = Some(RunningScan {
                                waiters: Waiters::default(),
                                cancel: cancel.clone(),
                                validation: request.is_library_validation(),
                            });
                            queue.edited.clear();
                            queue.last_edits.clear();
                        }
                        job = Some((request, cancel, false, Some(held)));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "claiming a pending shared scan failed");
                    }
                }
            }
            if job.is_none() {
                let next = {
                    let mut queue = lock_queue(&self.queue);
                    // The priority lane runs ahead of every queued scan.
                    let next = match queue.lane.pop_front() {
                        Some(pending) => Some(pending),
                        None => queue.pending.pop_front(),
                    };
                    if let Some(pending) = next {
                        let cancel = ScanCancel::new();
                        let waited = !pending.waiters.tickets.is_empty();
                        queue.running = Some(RunningScan {
                            waiters: pending.waiters,
                            cancel: cancel.clone(),
                            validation: pending.request.is_library_validation(),
                        });
                        // It reads every row afresh, even after a scan that
                        // ended without `finish_running`.
                        queue.edited.clear();
                        queue.last_edits.clear();
                        Some((pending.request, cancel, waited))
                    } else {
                        // Standing down under the same lock that a new request
                        // checks, so it is never left queued with no worker.
                        queue.worker = false;
                        queue.running = None;
                        None
                    }
                };
                let Some((request, cancel, waited)) = next else {
                    release.done = true;
                    self.progress.send_modify(|n| *n = n.wrapping_add(1));
                    break;
                };
                job = Some((request, cancel, waited, None));
            }
            let Some((request, cancel, waited, mut held)) = job else {
                continue;
            };
            // On PostgreSQL a non-priority scan runs only in the pod holding
            // its shared row. If another pod owns the same work, wait for its
            // outcome (or take over once its claim expires) instead of
            // reporting the local request completed early.
            if held.is_none()
                && !request.priority
                && let Some(claims) = &self.claims
            {
                match Self::claim_or_wait(claims, &request, &cancel).await {
                    Ok(ClaimedScan::Run(scan)) => held = Some(*scan),
                    Ok(ClaimedScan::Finished(result)) => {
                        lock_queue(&self.queue).finish_running(&result);
                        self.progress.send_modify(|n| *n = n.wrapping_add(1));
                        continue;
                    }
                    Err(error) => {
                        tracing::error!(
                            %error,
                            "claiming the shared scan row failed; the scan does not run"
                        );
                        lock_queue(&self.queue).finish_running(&ScanResult::Failed(format!(
                            "the scan claim failed: {error}"
                        )));
                        self.progress.send_modify(|n| *n = n.wrapping_add(1));
                        continue;
                    }
                }
            }
            let span = tracing::info_span!(
                "library_scan_pass",
                trigger = request.trigger.as_str(),
                scope = scope_label(&request.scope)
            );
            let begun = std::time::Instant::now();
            let task = self.spawn_scan(&request, &cancel, &span);
            release.request = Some(request.clone());
            release.scan_task = Some(task.abort_handle());
            let (result, pass) = Self::finish(task, &request, span, waited).await;
            crate::scan_metrics::scan_finished(
                request.trigger,
                result.metric_end(),
                pass.as_ref(),
                begun.elapsed(),
            );
            release.request = None;
            release.scan_task = None;
            if let Some(pass) = pass {
                total += pass;
            }
            {
                let mut queue = lock_queue(&self.queue);
                queue.finish_running(&result);
                // A scan that ends normally has handed every refresh it
                // served back; one that panicked has not.
                queue.fail_serving();
            }
            if let Some(mut scan) = held.take()
                && !scan.finish(&result).await
            {
                tracing::warn!("the scan's shared queue row was lost; its outcome was discarded");
            }
            self.progress.send_modify(|n| *n = n.wrapping_add(1));
        }
        let elapsed_ms = started.elapsed().as_millis();
        let (created, updated, unchanged, removed, skipped) = (
            total.created,
            total.updated,
            total.unchanged,
            total.removed,
            total.skipped,
        );
        // A drain that included a stopped pass did not complete.
        if total.stopped {
            tracing::info!(
                created,
                updated,
                unchanged,
                removed,
                skipped,
                elapsed_ms,
                "library scan stopped"
            );
        } else {
            tracing::info!(
                created,
                updated,
                unchanged,
                removed,
                skipped,
                elapsed_ms,
                "library scan complete"
            );
        }
    }

    /// Claims any pending shared row (not tied to a local request).
    async fn claim_arbitrary(
        claims: &Arc<ClaimWorker>,
    ) -> Result<Option<(ScanRequest, HeldScan)>, ServiceError> {
        loop {
            let Some(record) = claims.claim_scan(CLAIM_TTL_MS).await? else {
                return Ok(None);
            };
            let Some(request) = ScanRequest::from_claim_record(&record) else {
                let _ = claims
                    .finish_scan(&record, "failed", Some("unreadable scan request payload"))
                    .await;
                continue;
            };
            let cancel = ScanCancel::new();
            let held = HeldScan::start(Arc::clone(claims), record, cancel);
            return Ok(Some((request, held)));
        }
    }

    /// Enqueues `request` (with its serialized payload) and claims its shared
    /// row, or waits for the pod that owns the coalesced row and returns its
    /// outcome. A row that expires while waiting is reset and claimed.
    async fn claim_or_wait(
        claims: &Arc<ClaimWorker>,
        request: &ScanRequest,
        cancel: &ScanCancel,
    ) -> Result<ClaimedScan, ServiceError> {
        let (key, kind, target_id) = request.claim_row();
        let payload = serde_json::to_string(request).ok();
        claims
            .enqueue_scan_payload(
                &key,
                &kind,
                target_id.as_deref(),
                1,
                Some("scan"),
                payload.as_deref(),
            )
            .await?;
        loop {
            let Some(active) = claims.active_scan(&key).await? else {
                let Some(latest) = claims.latest_scan(&key).await? else {
                    return Ok(ClaimedScan::Finished(ScanResult::Failed(
                        "the shared scan row disappeared".to_owned(),
                    )));
                };
                return Ok(ClaimedScan::Finished(terminal_scan_result(
                    &latest.status,
                    latest.result,
                )));
            };
            match active.status.as_str() {
                "pending" => {
                    if let Some(record) = claims.claim_scan_row(active.id, CLAIM_TTL_MS).await? {
                        return Ok(ClaimedScan::Run(Box::new(HeldScan::start(
                            Arc::clone(claims),
                            record,
                            cancel.clone(),
                        ))));
                    }
                }
                "running" => {
                    if cancel.is_cancelled() {
                        return Ok(ClaimedScan::Finished(ScanResult::Stopped));
                    }
                    // A crashed owner's row is reset to pending here, so this
                    // waiting pod can take it over after the claim TTL.
                    let _ = claims.reset_expired_scans().await;
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                status => {
                    return Ok(ClaimedScan::Finished(terminal_scan_result(
                        status,
                        active.result,
                    )));
                }
            }
        }
    }

    /// Starts one scan on a task of its own, under `span`, reporting its
    /// progress to the waiting callers.
    fn spawn_scan(
        &self,
        request: &ScanRequest,
        cancel: &ScanCancel,
        span: &tracing::Span,
    ) -> tokio::task::JoinHandle<Result<crate::library_scan::ScanOutcome, ServiceError>> {
        let runner = Arc::clone(&self.runner);
        let queue = Arc::clone(&self.queue);
        let lane = QueueLane {
            queue: Arc::clone(&self.queue),
            progress: Arc::clone(&self.progress),
        };
        let request = request.clone();
        let cancel = cancel.clone();
        tokio::spawn(ferrofin_util::current_culture::scope(
            ferrofin_util::current_culture::capture(),
            async move {
                let report = move |percent: f64| lock_queue(&queue).report(percent);
                runner
                    .run(
                        &request.scope,
                        ScanRun::new(&request.options, &request.ancestors, &cancel)
                            .with_progress(&report)
                            .with_passes(request.passes)
                            .with_aggregate(request.aggregate)
                            .with_lane(&lane),
                    )
                    .await
            }
            .instrument(span.clone()),
        ))
    }

    /// Waits for one scan's task and logs how it ended, inside `span` (only
    /// while polled: the span never stays entered on a parked thread). A
    /// failure a caller waits for (`waited`) is that caller's to report.
    async fn finish(
        task: tokio::task::JoinHandle<Result<crate::library_scan::ScanOutcome, ServiceError>>,
        request: &ScanRequest,
        span: tracing::Span,
        waited: bool,
    ) -> (ScanResult, Option<crate::library_scan::ScanOutcome>) {
        let ended = task.instrument(span.clone()).await;
        let _entered = span.enter();
        match ended {
            Ok(Ok(pass)) if pass.stopped => {
                tracing::info!(
                    created = pass.created,
                    updated = pass.updated,
                    unchanged = pass.unchanged,
                    removed = pass.removed,
                    skipped = pass.skipped,
                    "library scan stopped before it finished"
                );
                (ScanResult::Stopped, Some(pass))
            }
            Ok(Ok(pass)) => {
                tracing::info!(
                    metadata_mode = ?request.options.metadata_refresh_mode,
                    image_mode = ?request.options.image_refresh_mode,
                    replace_all_metadata = request.options.replace_all_metadata,
                    replace_all_images = request.options.replace_all_images,
                    created = pass.created,
                    updated = pass.updated,
                    unchanged = pass.unchanged,
                    removed = pass.removed,
                    skipped = pass.skipped,
                    "library scan pass complete"
                );
                (ScanResult::Completed, Some(pass))
            }
            // Logged exactly once, at the outermost layer: here, unless a
            // caller waits for the scan and reports its failure itself (an
            // Identify refresh that ran as the worker's own pass).
            Ok(Err(err)) => {
                if waited {
                    tracing::debug!(%err, "library scan failed; its caller reports it");
                } else {
                    tracing::error!(%err, "library scan failed");
                }
                (ScanResult::Failed(err.to_string()), None)
            }
            // The panic itself is reported by the panic hook.
            Err(err) if err.is_panic() => {
                tracing::error!(%err, "library scan panicked");
                (
                    ScanResult::Failed(format!("library scan panicked: {err}")),
                    None,
                )
            }
            Err(_) => (ScanResult::Stopped, None),
        }
    }
}

/// A scan's shared queue row held while it runs: the fence plus its
/// heartbeat.
struct HeldScan {
    worker: Arc<ClaimWorker>,
    record: ScanRequestRecord,
    renewal: Option<tokio::task::JoinHandle<()>>,
}

impl HeldScan {
    fn start(worker: Arc<ClaimWorker>, record: ScanRequestRecord, cancel: ScanCancel) -> Self {
        let renewal_worker = Arc::clone(&worker);
        let renewal_record = record.clone();
        let renewal = tokio::spawn(async move {
            let mut deadline = crate::ha_leases::HeartbeatDeadline::new(CLAIM_TTL_MS);
            let mut ticker = tokio::time::interval(crate::ha_leases::renew_every(CLAIM_TTL_MS));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match renewal_worker
                    .heartbeat_scan(&renewal_record, CLAIM_TTL_MS)
                    .await
                {
                    Ok(true) => deadline.mark_ok(),
                    Ok(false) => {
                        tracing::warn!("the scan's shared queue claim was lost; stopping it");
                        cancel.cancel();
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "scan queue heartbeat failed");
                        if deadline.expired() {
                            tracing::warn!(
                                "scan queue heartbeat failed past its TTL; stopping the scan"
                            );
                            cancel.cancel();
                            return;
                        }
                    }
                }
            }
        });
        Self {
            worker,
            record,
            renewal: Some(renewal),
        }
    }

    /// Ends the row with the scan's outcome; `false` means the claim was lost
    /// and the outcome was discarded.
    async fn finish(&mut self, result: &ScanResult) -> bool {
        if let Some(renewal) = self.renewal.take() {
            renewal.abort();
        }
        let (status, detail) = match result {
            ScanResult::Completed => ("completed", None),
            ScanResult::Stopped => ("cancelled", None),
            ScanResult::Failed(message) => ("failed", Some(message.as_str())),
        };
        match self.worker.finish_scan(&self.record, status, detail).await {
            Ok(finished) => finished,
            Err(error) => {
                tracing::warn!(%error, "ending the shared scan row failed");
                false
            }
        }
    }
}

impl Drop for HeldScan {
    fn drop(&mut self) {
        if let Some(renewal) = self.renewal.take() {
            renewal.abort();
        }
    }
}

/// The scan queue's priority lane, as the running scan serves it.
struct QueueLane {
    queue: Arc<Mutex<ScanQueue>>,
    progress: Arc<tokio::sync::watch::Sender<u64>>,
}

impl QueueLane {
    /// Takes the first waiting refresh `wanted` takes off the lane.
    fn take(&self, wanted: impl Fn(&ScanRequest) -> bool) -> Option<LaneRefresh> {
        let mut queue = lock_queue(&self.queue);
        if queue.closed {
            return None;
        }
        let at = queue.lane.iter().position(|p| wanted(&p.request))?;
        let pending = queue.lane.remove(at)?;
        let key = queue.next_lane_key;
        queue.next_lane_key += 1;
        let cancel = ScanCancel::new();
        let refresh = LaneRefresh {
            target: pending.request.scope.clone(),
            options: pending.request.options.clone(),
            ancestors: pending.request.ancestors.clone(),
            passes: pending.request.passes,
            cancel: cancel.clone(),
            key,
        };
        queue.serving.insert(
            key,
            ServingRefresh {
                request: pending.request,
                waiters: pending.waiters,
                cancel,
            },
        );
        Some(refresh)
    }
}

impl PriorityLane for QueueLane {
    fn next(&self) -> Option<LaneRefresh> {
        self.take(|request| !request.folder)
    }

    fn next_item(&self) -> Option<LaneRefresh> {
        self.take(|request| matches!(request.scope, ScanTarget::Items(_)))
    }

    fn next_folder(&self, options: &MetadataRefreshOptions) -> Option<LaneRefresh> {
        self.take(|request| {
            request.folder && crate::library_scan::refresh_covers(&request.options, options)
        })
    }

    fn done(
        &self,
        refresh: LaneRefresh,
        outcome: &Result<crate::library_scan::ScanOutcome, ServiceError>,
    ) {
        let result = match outcome {
            Ok(pass) if pass.stopped => ScanResult::Stopped,
            Ok(pass) => {
                tracing::info!(
                    scope = scope_label(&refresh.target),
                    created = pass.created,
                    updated = pass.updated,
                    unchanged = pass.unchanged,
                    removed = pass.removed,
                    skipped = pass.skipped,
                    "refresh served inside the running scan"
                );
                ScanResult::Completed
            }
            Err(err) => ScanResult::Failed(err.to_string()),
        };
        let mut queue = lock_queue(&self.queue);
        let serving = queue.serving.remove(&refresh.key);
        let trigger = serving
            .as_ref()
            .map_or(ScanTrigger::Api, |serving| serving.request.trigger);
        let waited = serving.is_some_and(|serving| {
            let waited = !serving.waiters.tickets.is_empty();
            for ticket in serving.waiters.tickets {
                queue.sinks.remove(&ticket);
                queue.finished.insert(ticket, result.clone());
            }
            waited
        });
        drop(queue);
        crate::scan_metrics::lane_refresh_finished(
            trigger,
            result.metric_end(),
            outcome.as_ref().ok(),
        );
        // Logged once, at the outermost layer: a caller waiting for the
        // refresh (Identify → Apply) reports its failure itself; a queued
        // one's is reported here.
        if let (ScanResult::Failed(err), false) = (&result, waited) {
            tracing::error!(%err, scope = scope_label(&refresh.target), "refresh failed");
        }
        self.progress.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn edited(&self) -> Vec<Uuid> {
        std::mem::take(&mut lock_queue(&self.queue).edited)
    }

    fn edit_mark(&self) -> u64 {
        lock_queue(&self.queue).edit_count
    }

    fn edited_since(&self, id: Uuid, mark: u64) -> bool {
        lock_queue(&self.queue)
            .last_edits
            .get(&id)
            .is_some_and(|&edit| edit > mark)
    }
}

/// Releases the worker's claim if its task is dropped before it drained
/// the queue (the runtime shutting down, or the worker panicking), so the
/// queue never waits on a worker that no longer exists. The scan it was
/// running is aborted — it cannot outlive its worker and overlap the next
/// one — and goes back to the head of the queue for its waiters, one of
/// which starts a new worker.
struct WorkerRelease {
    queue: Arc<Mutex<ScanQueue>>,
    progress: Arc<tokio::sync::watch::Sender<u64>>,
    /// The request the worker is running.
    request: Option<ScanRequest>,
    /// The task running it.
    scan_task: Option<tokio::task::AbortHandle>,
    done: bool,
}

impl Drop for WorkerRelease {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(task) = self.scan_task.take() {
            task.abort();
        }
        let mut queue = lock_queue(&self.queue);
        queue.worker = false;
        if let (Some(running), Some(request)) = (queue.running.take(), self.request.take()) {
            running.cancel.cancel();
            if !queue.closed {
                let pending = PendingScan {
                    request,
                    waiters: running.waiters,
                };
                if pending.request.priority {
                    queue.lane.push_front(pending);
                } else {
                    queue.pending.push_front(pending);
                }
            }
        }
        // The lane refreshes the aborted scan was serving go back to the
        // head of the lane for their waiters.
        let serving: Vec<ServingRefresh> = queue.serving.drain().map(|(_, s)| s).collect();
        for refresh in serving {
            refresh.cancel.cancel();
            if !queue.closed {
                queue.lane.push_front(PendingScan {
                    request: refresh.request,
                    waiters: refresh.waiters,
                });
            }
        }
        drop(queue);
        self.progress.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// A waiting caller's ticket, withdrawn however the caller stops waiting.
struct QueuedTicket {
    queue: Arc<Mutex<ScanQueue>>,
    ticket: u64,
}

impl Drop for QueuedTicket {
    fn drop(&mut self) {
        lock_queue(&self.queue).withdraw(self.ticket);
    }
}

impl std::fmt::Debug for FerrofinLibraryManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinLibraryManager")
            .finish_non_exhaustive()
    }
}

impl FerrofinLibraryManager {
    /// Creates a library manager over the injected persistence repositories.
    #[must_use]
    pub fn new(
        items: Arc<dyn ItemRepository>,
        counts: Arc<dyn ItemCountService>,
        persistence: Arc<dyn ItemPersistenceService>,
        people: Arc<dyn PeopleRepository>,
    ) -> Self {
        Self {
            items,
            dashboard_configuration: None,
            collections: Arc::new(std::sync::OnceLock::new()),
            visibility: None,
            virtual_folders: None,
            counts,
            persistence,
            people,
            scanner: None,
            scan_queue: Arc::new(Mutex::new(ScanQueue::default())),
            scan_progress: Arc::new(tokio::sync::watch::Sender::new(0)),
            refresh_task: Arc::new(std::sync::OnceLock::new()),
            requested_scans: Arc::new(Mutex::new(Vec::new())),
            version_links: Arc::default(),
            scan_tracker: None,
            chapters: None,
            linked_children: None,
            user_root: None,
            years: None,
            id_derivation: crate::item_type_lookup::IdDerivation::Jellyfin {
                program_data_path: None,
            },
            by_name: None,
            user_views: None,
            changed: None,
            app_paths: None,
            item_data: None,
            item_values_write_chunk: DEFAULT_ITEM_VALUES_WRITE_CHUNK as usize,
            providers: None,
            claims: None,
            recording_paths: None,
        }
    }

    /// Sets how many items' `ItemValues` one writer transaction of
    /// `update_items` rewrites (a value below 1 is taken as 1). The
    /// composition root sets it from the server's settings; unit tests keep
    /// [`DEFAULT_ITEM_VALUES_WRITE_CHUNK`].
    #[must_use]
    pub fn with_item_values_write_chunk(mut self, chunk: usize) -> Self {
        self.item_values_write_chunk = chunk.max(1);
        self
    }

    /// Configure live dashboard display options for controller folder browses.
    #[must_use]
    pub fn with_dashboard_configuration(
        mut self,
        config: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    ) -> Self {
        self.dashboard_configuration = Some(config);
        self
    }

    /// CollectionManager owns the library manager. The reverse reference is
    /// weak so the Folder post-filter consumer cannot create an Arc cycle.
    pub fn attach_collections(
        &self,
        collections: &Arc<dyn ferrofin_traits::collections::CollectionManager>,
    ) {
        let _ = self.collections.set(Arc::downgrade(collections));
    }

    /// Runs every scan a library change queues (`queue_library_scan`,
    /// `queue_library_scan_scoped`) as a run of the "Scan Media Library"
    /// task `tasks` holds, as upstream's `QueueLibraryScan` queues
    /// `RefreshMediaLibraryTask`. Called once by the composition root.
    pub fn attach_refresh_task(&self, tasks: &Arc<crate::FerrofinTaskManager>) {
        let _ = self.refresh_task.set(Arc::downgrade(tasks));
    }

    async fn folder_display_result(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Option<QueryResult<BaseItemEntity>>, ServiceError> {
        if !query.apply_folder_display_options || !query.item_ids.is_empty() {
            return Ok(None);
        }
        let Some(config) = &self.dashboard_configuration else {
            return Ok(None);
        };
        let config = config.configuration().await?;
        let movies = config.enable_grouping_movies_into_collections;
        let shows = config.enable_grouping_shows_into_collections;
        // Disabled recursive queries need no parent or collection reads. Plain
        // Folder queries still use the pinned Filter→SortAndPage contract.
        if query.recursive
            && query.parent_type != Some(BaseItemKind::Season)
            && query.collapse_box_set_items.is_none()
            && !movies
            && !shows
            && query.user.is_some()
            && !post_filters_containers(query)
        {
            return Ok(None);
        }
        let mut resolved = query.clone();
        if resolved.parent_type.is_none()
            && !resolved.parent_id.is_nil()
            && let Some(parent) = self.parent_item(&resolved).await?
        {
            resolved.parent_type = serde_json::from_value(serde_json::Value::String(
                parent
                    .type_
                    .rsplit('.')
                    .next()
                    .unwrap_or(&parent.type_)
                    .to_owned(),
            ))
            .ok();
        }
        // Series queries use their own SQL options; Channel queries return
        // through ChannelManager. Neither invokes Folder's automatic policy.
        if !resolved.folder_query_recursive
            && matches!(
                resolved.parent_type,
                Some(BaseItemKind::Series | BaseItemKind::Channel)
            )
        {
            return Ok(None);
        }
        // Season.GetItemsInternal calls its live GetEpisodes consumer, then
        // Filter/PostFilterAndSort. It never substitutes a collection.
        if !resolved.folder_query_recursive
            && resolved.parent_type == Some(BaseItemKind::Season)
            && resolved.user.is_some()
        {
            resolved.collapse_box_set_items = None;
            return self
                .season_display_result(&resolved, config.display_specials_within_seasons)
                .await
                .map(Some);
        }
        // ItemsController's user-root shortcut and nonrecursive UserView
        // builders have their own GetResult contract, outside Folder's policy.
        if !resolved.recursive
            && (!resolved.item_ids.is_empty()
                || (resolved.user_root_children
                    && (resolved.parent_id.is_nil()
                        || resolved.parent_type == Some(BaseItemKind::UserRootFolder)))
                || resolved.parent_type == Some(BaseItemKind::UserView))
        {
            return Ok(None);
        }
        let should_collapse = folder_should_collapse(&resolved, movies, shows);
        // `BoxSet.GetChildren` orders the set's direct members by its
        // `DisplayOrder` (`BoxSet.cs:116-132`) unless the request names an order
        // of its own. A recursive listing is the repository query, which does
        // not (measured against Jellyfin 12.2: name order whatever the set says).
        self.apply_box_set_order(&mut resolved).await?;
        // These domain overrides never substitute in plain Folder views.
        // Preserve their existing browse consumers; music child-selection
        // semantics are a separate source gap.
        if !resolved.recursive
            && matches!(
                resolved.parent_type,
                Some(BaseItemKind::BoxSet | BaseItemKind::MusicAlbum | BaseItemKind::MusicArtist)
            )
        {
            return self.direct_children(resolved).await.map(Some);
        }
        if resolved.recursive {
            if !resolved.force_direct && should_collapse {
                resolved.collapse_box_set_items = Some(true);
                resolved.collapse_box_set_item_types = if movies && shows {
                    Vec::new()
                } else {
                    [(movies, BaseItemKind::Movie), (shows, BaseItemKind::Series)]
                        .into_iter()
                        .filter_map(|(enabled, kind)| enabled.then_some(kind))
                        .collect()
                };
            }
            // Pinned QueryRecursive does not clear an explicit true when its
            // auto-collapse gate fails, or when ForceDirect bypasses that gate.
            if post_filters_containers(&resolved) {
                return self.query_with_post_filtering(&resolved).await.map(Some);
            }
            return self.items.get_items(&resolved).await.map(Some);
        }
        // Plain Folder.GetItemsInternal filters visible unpaged children even
        // with both grouping flags disabled. D01 owns the reusable pinned
        // UserViewBuilder.Filter seam; keep sorting/paging after substitution.
        let children = self.visible_folder_children(&resolved).await?;
        let children = self.items.filter_folder_children(children, query).await?;
        let items = if should_collapse && (movies || shows) && resolved.user.is_some() {
            self.collapse_folder_children(children, query, movies, shows)
                .await?
        } else {
            children
        };
        self.folder_post_filter_result(items, query).await.map(Some)
    }

    /// The query's parent: the row its caller already read
    /// ([`InternalItemsQuery::known_parent_row`]), else read now. Upstream's
    /// folder is the item the controller read, so a browse reads its parent
    /// once.
    async fn parent_item(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Option<Arc<BaseItemEntity>>, ServiceError> {
        if let Some(row) = query.known_parent_row() {
            return Ok(Some(Arc::clone(row)));
        }
        Ok(self
            .items
            .retrieve_item(query.parent_id)
            .await?
            .map(Arc::new))
    }

    /// Season.GetItemsInternal: select aired episodes before Filter and paging.
    /// The existing LibraryManager traits query seam keeps API independent of core.
    async fn season_display_result(
        &self,
        query: &InternalItemsQuery,
        include_specials: bool,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        let season = self.parent_item(query).await?;
        let episodes = match season {
            Some(season) => {
                season_episode_rows(
                    self.items.as_ref(),
                    query.parent_id,
                    Arc::unwrap_or_clone(season),
                    query,
                    include_specials,
                )
                .await?
            }
            None => Vec::new(),
        };
        let episodes = self.items.filter_folder_children(episodes, query).await?;
        self.folder_post_filter_result(episodes, query).await
    }

    /// Load physical and linked Folder children with the existing access checks.
    async fn visible_folder_children(
        &self,
        resolved: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let mut child_query = InternalItemsQuery {
            user: resolved.user.clone(),
            parent_id: resolved.parent_id,
            parent_type: resolved.parent_type,
            parent_row: resolved.parent_row.clone(),
            group_by_presentation_unique_key: false,
            ..InternalItemsQuery::default()
        };
        let children = if matches!(
            resolved.parent_type,
            Some(BaseItemKind::AggregateFolder | BaseItemKind::UserRootFolder)
        ) {
            // Folder.GetChildren's physical-root arm delegates to the user
            // root, retaining its access exemptions and virtual children.
            if let Some(root) = self.get_user_root_folder().await? {
                child_query.parent_id = Uuid::parse_str(&root.id)
                    .map_err(|error| ServiceError::backend(error.to_string()))?;
                child_query.parent_type = Some(BaseItemKind::UserRootFolder);
                child_query.user_root_children = true;
                self.items.get_items(&child_query).await?.items
            } else {
                Vec::new()
            }
        } else {
            let children = self.items.get_folder_children(&child_query).await?;
            self.visible_children(children, resolved).await?
        };
        Ok(children)
    }

    /// The `children` of `resolved.parent_id` that `Folder.GetChildren(user)`
    /// keeps: each child's `IsVisible(user)` and, for a box set or playlist,
    /// `GetLinkedChildren(user)`'s owner/library check. All of them without
    /// a user.
    async fn visible_children(
        &self,
        children: Vec<ferrofin_traits::persistence::FolderChild>,
        resolved: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let Some(user) = resolved.user.as_ref() else {
            return Ok(children.into_iter().map(|child| child.item).collect());
        };
        let filter_linked = matches!(
            resolved.parent_type,
            Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
        );
        let roots = if filter_linked && children.iter().any(|child| child.linked) {
            if let Some(root) = self.get_user_root_folder().await? {
                let root_query = InternalItemsQuery {
                    user: Some(user.clone()),
                    parent_id: Uuid::parse_str(&root.id)
                        .map_err(|error| ServiceError::backend(error.to_string()))?,
                    user_root_children: true,
                    group_by_presentation_unique_key: false,
                    ..InternalItemsQuery::default()
                };
                self.items.get_items(&root_query).await?.items
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let visibility = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("folder visibility is not configured"))?;
        visibility
            .folder_children(children, user, filter_linked, &roots)
            .await
    }

    /// A box set's, album's or artist's own listing: the repository query,
    /// with no collection substitution, less the box-set members the user may
    /// not see ([`Self::hidden_box_set_members`]). It always counts, whatever
    /// the request says: upstream's `PostFilterAndSort` → `SortAndPage` totals
    /// every child before it pages.
    async fn direct_children(
        &self,
        mut resolved: InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        resolved.collapse_box_set_items = None;
        resolved.enable_total_record_count = true;
        let hidden = self.hidden_box_set_members(&resolved).await?;
        resolved.exclude_item_ids.extend(hidden);
        self.items.get_items(&resolved).await
    }

    /// The members of box set `resolved.parent_id` that [`Self::visible_children`]
    /// drops for `resolved.user` (gl-571): `BoxSet.FilterLinkedChildrenPerUser`
    /// keeps a member only from a library the user can open
    /// (v12.2 `Folder.cs:1736-1793`), and `GetChildren(user)` only one the
    /// user `IsVisible` to, which the SQL's parental filter already applies. The listing excludes them by id, so its
    /// SQL keeps the set's order and paging. None for another parent or
    /// without a user.
    async fn hidden_box_set_members(
        &self,
        resolved: &InternalItemsQuery,
    ) -> Result<Vec<Uuid>, ServiceError> {
        if resolved.parent_type != Some(BaseItemKind::BoxSet) || resolved.user.is_none() {
            return Ok(Vec::new());
        }
        let children = self
            .items
            .get_folder_children(&InternalItemsQuery {
                user: resolved.user.clone(),
                parent_id: resolved.parent_id,
                parent_type: resolved.parent_type,
                parent_row: resolved.parent_row.clone(),
                group_by_presentation_unique_key: false,
                ..InternalItemsQuery::default()
            })
            .await?;
        let ids: Vec<String> = children.iter().map(|child| child.item.id.clone()).collect();
        let visible: std::collections::HashSet<String> = self
            .visible_children(children, resolved)
            .await?
            .into_iter()
            .map(|item| item.id)
            .collect();
        Ok(ids
            .iter()
            .filter(|id| !visible.contains(*id))
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    /// Orders a box set's listing by its `DisplayOrder`: `Enum.TryParse<
    /// ItemSortBy>` of the stored text (a name, or a number — a value that is
    /// not an `ItemSortBy` falls back to `PremiereDate`, the constructor's
    /// default for a set that stored none), ascending; `Default` keeps the order
    /// the members were added in.
    async fn apply_box_set_order(
        &self,
        query: &mut InternalItemsQuery,
    ) -> Result<(), ServiceError> {
        use ferrofin_model::{dto::SortOrder, live_tv::ItemSortBy};
        if query.parent_type != Some(BaseItemKind::BoxSet)
            || query.recursive
            || !query.order_by.is_empty()
        {
            return Ok(());
        }
        let Some(set) = self.parent_item(query).await? else {
            return Ok(());
        };
        let data = crate::item_data::parse_data(set.data.as_deref());
        let stored = data.get("DisplayOrder").and_then(serde_json::Value::as_str);
        let sort_by = box_set_sort_by(stored);
        if sort_by == ItemSortBy::Default {
            query.linked_order_of = Some(query.parent_id);
        } else {
            query.order_by = vec![(sort_by, SortOrder::Ascending)];
        }
        Ok(())
    }

    /// Substitute eligible movie or series children through CollectionManager.
    async fn collapse_folder_children(
        &self,
        children: Vec<BaseItemEntity>,
        query: &InternalItemsQuery,
        movies: bool,
        shows: bool,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let Some(collections) = self.collections.get().and_then(std::sync::Weak::upgrade) else {
            return Err(ServiceError::backend(
                "collection collapsing is not configured",
            ));
        };
        let (eligible, remaining): (Vec<_>, Vec<_>) = if movies && shows {
            (children, Vec::new())
        } else {
            children.into_iter().partition(|item| {
                let kind = item.type_.rsplit('.').next().unwrap_or(&item.type_);
                (movies && kind == "Movie") || (shows && kind == "Series")
            })
        };
        let mut items = collections
            .collapse_items_within_box_sets(&eligible, query.user.as_deref())
            .await?;
        items.extend(remaining);
        Ok(items)
    }

    /// `Folder.QueryWithPostFiltering` (v12.2 Folder.cs:1019-1062): the whole
    /// unpaged list (or, with `adjacent_to`, its adjacency window, which the
    /// SQL path trims before this filter, as `GetItemList` does upstream),
    /// kept to what the user may open (`IsVisibleStandalone`), then counted
    /// and paged in memory. The total is 0 when the caller did not ask for
    /// it, as upstream.
    async fn query_with_post_filtering(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        let unpaged = InternalItemsQuery {
            start_index: None,
            limit: None,
            checks_playlist_visibility: true,
            ..query.clone()
        };
        let mut items = self.items.get_item_list(&unpaged).await?;
        if let Some(user) = &query.user {
            let visibility = self
                .visibility
                .as_ref()
                .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
            let mut visible = visibility.visible(&items, user, true).await?.into_iter();
            items.retain(|_| visible.next().unwrap_or(false));
        }
        let total = if query.enable_total_record_count {
            i32::try_from(items.len()).unwrap_or(i32::MAX)
        } else {
            0
        };
        let start_index = query.start_index.unwrap_or(0);
        let start = usize::try_from(start_index.max(0)).unwrap_or(usize::MAX);
        let limit = query
            .limit
            .map_or(usize::MAX, |limit| usize::try_from(limit).unwrap_or(0));
        Ok(QueryResult::new(
            Some(start_index),
            Some(total),
            items.into_iter().skip(start).take(limit).collect(),
        ))
    }

    /// Apply Folder name rechecks, stable sorting, adjacency, counts and paging.
    async fn folder_post_filter_result(
        &self,
        mut items: Vec<BaseItemEntity>,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        // Folder.PostFilterAndSort re-applies only these three letter filters
        // after replacing matching members with differently named collections.
        if query.user.is_some() {
            items.retain(|item| folder_name_matches(item, query));
        }
        items = self.items.sort_folder_children(items, query).await?;
        if let Some(adjacent) = query.adjacent_to.filter(|id| !id.is_nil()) {
            items = crate::item_repository::adjacent_window(items, |item| {
                Uuid::parse_str(&item.id).ok() == Some(adjacent)
            });
        }
        let total = i32::try_from(items.len()).unwrap_or(i32::MAX);
        Ok(QueryResult::new(
            Some(query.start_index.unwrap_or(0)),
            Some(total),
            crate::item_repository::page(items, query),
        ))
    }

    /// Installs the standalone item-visibility evaluator.
    #[must_use]
    pub fn with_visibility(
        mut self,
        visibility: Arc<crate::item_visibility::ItemVisibility>,
    ) -> Self {
        self.visibility = Some(visibility);
        self
    }

    /// Attaches the server's directories, which a file-deleting delete needs
    /// (see the `app_paths` field).
    #[must_use]
    pub fn with_app_paths(
        mut self,
        paths: Arc<crate::app_paths::FerrofinServerApplicationPaths>,
    ) -> Self {
        self.app_paths = Some(paths);
        self
    }

    /// Reads the files Live TV is writing right now: deleting a video leaves
    /// its folder in place while one of them is inside it.
    #[must_use]
    pub fn with_recording_paths(
        mut self,
        read: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        self.recording_paths = Some(read);
        self
    }

    /// Attaches the metadata-folder and extracted-data cleanup every delete
    /// runs before the rows go, the one the scanner's removals share.
    #[must_use]
    pub fn with_item_data_cleanup(
        mut self,
        cleanup: Arc<crate::item_data_cleanup::ItemDataCleanup>,
    ) -> Self {
        self.item_data = Some(cleanup);
        self
    }

    /// Attach library options for request-time series grouping decisions.
    #[must_use]
    pub fn with_virtual_folders(
        mut self,
        folders: Arc<dyn ferrofin_traits::library::VirtualFolderManager>,
    ) -> Self {
        self.virtual_folders = Some(folders);
        self
    }

    /// Exposes queued scan scopes to the shared library progress reader.
    #[must_use]
    pub fn with_scan_progress(
        mut self,
        tracker: &crate::scan_progress::ScanProgressTracker,
    ) -> Self {
        let queue = Arc::downgrade(&self.scan_queue);
        tracker.set_queue_reader(Arc::new(move |library, locations| {
            let Some(queue) = queue.upgrade() else {
                return false;
            };
            let queue = lock_queue(&queue);
            queue
                .pending
                .iter()
                .chain(queue.lane.iter())
                .any(|pending| {
                    let paths = match &pending.request.scope {
                        ScanTarget::All => return true,
                        ScanTarget::Library(id) => return *id == library,
                        ScanTarget::Paths(paths)
                        | ScanTarget::Changed(paths)
                        | ScanTarget::Items(paths) => paths,
                        ScanTarget::Artist { folders, .. } => folders,
                    };
                    paths.iter().any(|path| {
                        locations
                            .iter()
                            .any(|location| std::path::Path::new(path).starts_with(location))
                    })
                })
        }));
        self.scan_tracker = Some(tracker.clone());
        self
    }

    /// Attaches the `UserRootFolder` provisioner so `get_user_root_folder`
    /// creates the root on first use, as Jellyfin's `GetUserRootFolder()` does.
    #[must_use]
    pub fn with_user_root(mut self, store: crate::user_root_folder::UserRootFolderStore) -> Self {
        self.user_root = Some(store);
        self
    }

    /// Sets how this database derives an item's id from its path (the
    /// `item_id_derivation` meta), which finds a stacked video's parts.
    #[must_use]
    pub fn with_id_derivation(mut self, mode: crate::item_type_lookup::IdDerivation) -> Self {
        self.id_derivation = mode;
        self
    }

    /// Attaches the `Year` provisioner so a by-name `Year` lookup creates the
    /// item on demand (`GetYear` → `CreateItemByName<Year>`).
    #[must_use]
    pub fn with_years(mut self, store: crate::years::YearStore) -> Self {
        self.years = Some(store);
        self
    }

    /// `GetYear` for every slot of a by-name `Year` resolution that came back
    /// empty: a name that parses as a positive year gets its row created
    /// (directory + item) and the slot filled. No-op without the provisioner.
    async fn create_missing_years(
        &self,
        names: &[String],
        resolved: &mut [Option<BaseItemEntity>],
    ) -> Result<(), ServiceError> {
        let Some(years) = &self.years else {
            return Ok(());
        };
        let missing: Vec<i32> = names
            .iter()
            .zip(resolved.iter())
            .filter(|(_, row)| row.is_none())
            .filter_map(|(name, _)| name.trim().parse::<i32>().ok())
            .filter(|y| *y > 0)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let created = years.ensure_missing(&missing).await?;
        for (name, slot) in names.iter().zip(resolved.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            let Some(year) = name.trim().parse::<i32>().ok().filter(|y| *y > 0) else {
                continue;
            };
            let Some(id) = years.id_of(year) else {
                continue;
            };
            // Prefer the entity just written; a year whose row exists but
            // did not match by CleanName, or that another request created
            // meanwhile, reads back from storage.
            let row = match created
                .iter()
                .find(|e| e.id.eq_ignore_ascii_case(&guid_to_db(id)))
            {
                Some(row) => Some(row.clone()),
                None => self.items.retrieve_item(id).await?,
            };
            *slot = row;
        }
        Ok(())
    }

    /// Attaches the `Genre`/`MusicGenre`/`Studio`/`MusicArtist` provisioner so a
    /// by-name lookup creates the item on demand — the rest of the
    /// `CreateItemByName<T>` family [`with_years`](Self::with_years) covers for
    /// `Year`. Without it those lookups 404 a name the library does not carry,
    /// where Jellyfin answers 200 with a freshly created row.
    #[must_use]
    pub fn with_by_name_store(mut self, store: crate::by_name_store::ByNameStore) -> Self {
        self.by_name = Some(store);
        self
    }

    /// Attaches the user-view manager whose sub-views a movies or TV view
    /// lists when browsed without `Recursive` (`UserViewBuilder.GetMovieFolders`,
    /// `GetTvView`), and its genres views theirs.
    #[must_use]
    pub fn with_user_views(mut self, user_views: Arc<crate::FerrofinUserViewManager>) -> Self {
        self.user_views = Some(user_views);
        self
    }

    /// Resolves each of `names` to its by-name row of `kind`, one slot per
    /// input name in order, WITHOUT creating anything.
    ///
    /// One `CleanName IN (…)` query for the whole page (the batch form of the
    /// C# `GetItemList(new InternalItemsQuery { Name = …, IncludeItemTypes =
    /// [kind] }).FirstOrDefault()`). Shared by [`get_named_items`], which then
    /// adds the `CreateItemByName` write, and by `find_named_item`, which does
    /// not — the same split C# makes between `GetGenre` and
    /// `GetItemFromSlugName`. A `Person` is read by id instead
    /// ([`Self::resolve_person_rows`]).
    ///
    /// [`get_named_items`]: ferrofin_traits::library::LibraryManager::get_named_items
    async fn resolve_named_rows(
        &self,
        kind: BaseItemKind,
        trimmed: &[String],
    ) -> Result<Vec<Option<BaseItemEntity>>, ServiceError> {
        if kind == BaseItemKind::Person {
            return self.resolve_person_rows(trimmed).await;
        }
        let lookup: Vec<String> = trimmed.iter().filter(|n| !n.is_empty()).cloned().collect();
        if lookup.is_empty() {
            return Ok(vec![None; trimmed.len()]);
        }
        let rows = self
            .items
            .get_item_list(&InternalItemsQuery {
                names: lookup,
                include_item_types: vec![kind],
                ..InternalItemsQuery::default()
            })
            .await?;
        // Key by the row's stored CleanName (what the query matched on); first
        // match wins, mirroring `FirstOrDefault`.
        let mut by_clean: HashMap<String, BaseItemEntity> = HashMap::new();
        for row in rows {
            if let Some(clean) = row.clean_name.clone() {
                by_clean.entry(clean).or_insert(row);
            }
        }
        Ok(trimmed
            .iter()
            .map(|n| {
                if n.is_empty() {
                    None
                } else {
                    by_clean.get(&crate::text_util::get_clean_value(n)).cloned()
                }
            })
            .collect())
    }

    /// `LibraryManager.GetPerson` for each of `names`: the `Person` row at the
    /// id the name derives
    /// ([`find_person_item_ids`](ferrofin_traits::persistence::PeopleRepository::find_person_item_ids)),
    /// one slot per name. Not the first row with the name's `CleanName`:
    /// spellings sharing one are each their own person upstream.
    async fn resolve_person_rows(
        &self,
        names: &[String],
    ) -> Result<Vec<Option<BaseItemEntity>>, ServiceError> {
        let ids = self.people.find_person_item_ids(names).await?;
        let mut found: Vec<Uuid> = ids.iter().flatten().copied().collect();
        found.sort_unstable();
        found.dedup();
        let rows: HashMap<Uuid, BaseItemEntity> = if found.is_empty() {
            HashMap::new()
        } else {
            self.items
                .retrieve_items(&found)
                .await?
                .into_iter()
                .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row)))
                .collect()
        };
        Ok(ids
            .into_iter()
            .map(|id| id.and_then(|id| rows.get(&id).cloned()))
            .collect())
    }

    /// `CreateItemByName<T>` for every by-name slot that came back empty.
    ///
    /// `Year` keeps its own provisioner (its names must parse as a positive
    /// year); the other four go through [`ByNameStore`](crate::by_name_store::ByNameStore).
    async fn create_missing_by_name(
        &self,
        kind: BaseItemKind,
        names: &[String],
        resolved: &mut [Option<BaseItemEntity>],
    ) -> Result<(), ServiceError> {
        if kind == BaseItemKind::Year {
            return self.create_missing_years(names, resolved).await;
        }
        let Some(store) = &self.by_name else {
            return Ok(());
        };
        for (name, slot) in names.iter().zip(resolved.iter_mut()) {
            if slot.is_some() || name.is_empty() {
                continue;
            }
            let Some(id) = store.ensure(kind, name).await? else {
                continue;
            };
            *slot = self.items.retrieve_item(id).await?;
        }
        Ok(())
    }

    /// Attaches the linked-children seam a merge re-points playlist and
    /// collection entries through.
    #[must_use]
    pub fn with_linked_children(
        mut self,
        linked_children: Arc<dyn ferrofin_traits::persistence::LinkedChildrenService>,
    ) -> Self {
        self.linked_children = Some(linked_children);
        self
    }

    /// Attaches the chapter seam so chapter thumbnails can be served (their
    /// paths live on the chapter rows, not in the item's image rows).
    #[must_use]
    pub fn with_chapters(
        mut self,
        chapters: Arc<dyn ferrofin_traits::persistence::ChapterRepository>,
    ) -> Self {
        self.chapters = Some(chapters);
        self
    }

    /// Attaches the debounced `LibraryChanged` notifier so item writes
    /// announce themselves to open clients.
    #[must_use]
    pub fn with_change_notifier(
        mut self,
        notifier: Arc<crate::library_changed_notifier::LibraryChangedNotifier>,
    ) -> Self {
        self.changed = Some(notifier);
        self
    }

    /// Attaches the provider manager an item's refresh goes through when no
    /// scan covers the item (a box set, a person, a virtual season…).
    #[must_use]
    pub fn with_providers(
        mut self,
        providers: Arc<dyn ferrofin_traits::providers::ProviderManager>,
    ) -> Self {
        self.providers = Some(providers);
        self
    }

    /// Attaches the filesystem scanner so `queue_library_scan` actually walks the
    /// libraries. Called once by the composition root.
    #[must_use]
    pub fn with_scanner(mut self, scanner: Arc<crate::library_scan::LibraryScanner>) -> Self {
        self.scanner = Some(scanner);
        self
    }

    /// Attaches a scan stand-in in place of the filesystem scanner.
    #[cfg(test)]
    pub(crate) fn with_scan_runner(mut self, runner: Arc<dyn ScanRunner>) -> Self {
        self.scanner = Some(runner);
        self
    }

    /// Attaches the shared scan queue's worker side (PostgreSQL): a queued
    /// scan claims its database row first and runs only in the pod holding it
    /// (HA-06). SQLite keeps its single-process queue.
    #[must_use]
    pub fn with_claim_worker(mut self, claims: Arc<ClaimWorker>) -> Self {
        self.claims = Some(claims);
        self
    }
}

/// The file and metadata half of `LibraryManager.DeleteItem`
/// (`LibraryManager.cs:421-625`); which paths go, and how a failure is
/// handled, is [`crate::item_deletion`]'s.
impl FerrofinLibraryManager {
    /// A stored path with Jellyfin's `%AppDataPath%`/`%MetadataPath%` tokens
    /// expanded: every row under the data or metadata directory is stored
    /// that way, an adopted one's and one Ferrofin saved alike (gl-1581); a
    /// row an earlier Ferrofin saved there may still carry the resolved path
    /// (gl-1616).
    fn expand_path(&self, stored: &str) -> String {
        self.app_paths.as_ref().map_or_else(
            || stored.to_owned(),
            |paths| {
                crate::virtual_paths::VirtualPathExpander::from_paths(Arc::clone(paths))
                    .expand(stored)
            },
        )
    }

    /// `if ((options.DeleteFileLocation && item.IsFileProtocol) || …)`: the
    /// item's `GetDeletePaths`, in order, through `DeleteItemPath`. A
    /// channel item's media is its channel's (`options.DeleteFileLocation =
    /// false`, `:425-440`), and an item with no path or a streamed one has
    /// nothing to delete. A video's folder stays while a recording is written
    /// in it ([`Self::with_recording_paths`]).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] when the item's directory cannot be listed
    /// or its first path cannot be deleted — upstream's rethrown exception,
    /// which leaves every row in place.
    async fn delete_item_files(
        &self,
        id: Uuid,
        row: &BaseItemEntity,
        kind: BaseItemKind,
    ) -> Result<(), ServiceError> {
        let channel = row
            .channel_id
            .as_deref()
            .and_then(|c| Uuid::parse_str(c).ok())
            .filter(|c| !c.is_nil());
        let Some(stored) = row.path.as_deref().filter(|p| !p.is_empty()) else {
            return Ok(());
        };
        let path = self.expand_path(stored);
        if channel.is_some() || !crate::media_info_resolver::is_file_protocol(&path) {
            return Ok(());
        }
        let (_, protected) = self.delete_guard().await?;
        let recording_paths = self.recording_paths.clone();
        let mut row = row.clone();
        tokio::task::spawn_blocking(move || {
            let mut paths = crate::item_deletion::delete_paths(&row, kind, &path)?;
            // A delete never removes a protected folder — a video wrongly
            // stored as not mixed at a library's root would name the
            // library's own folder.
            if let Some(target) = paths
                .iter()
                .find(|target| protected.covers(&target.path.to_string_lossy()))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to delete {}: a library folder or a folder above one",
                        target.path.display()
                    ),
                ));
            }
            let recordings = recording_paths.map_or_default(|read| read());
            // ACCEPTED DIVERGENCE (owner decision 2026-12-23, gl-1693): while
            // Live TV records into the folder a video would take with it, the
            // video goes as one in a mixed folder does, its own file and
            // sidecars alone. Upstream removes the folder, recording and all.
            if let Some(recording) =
                crate::item_deletion::recording_beside(&paths, &path, &recordings)
            {
                tracing::info!(
                    item_id = %id,
                    path,
                    recording,
                    "a recording is in progress in this item's folder; deleting only the item's own files"
                );
                row.is_in_mixed_folder = true;
                paths = crate::item_deletion::delete_paths(&row, kind, &path)?;
            }
            crate::item_deletion::delete_item_paths(&paths)
        })
        .await
        .map_err(|e| ServiceError::Backend(format!("deleting item {id}'s files: {e}")))?
        .map_err(|e| ServiceError::Backend(format!("deleting item {id}'s files: {e}")))
    }
}

impl FerrofinLibraryManager {
    /// The rest of `LibraryManager.DeleteItem` (`LibraryManager.cs:554-625`)
    /// once its version handling is done: the internal metadata (the
    /// item's and a folder's children's), then — with
    /// `delete_file_location` — its files (the first path's failure stops
    /// the delete with every row in place), then the extracted data, then
    /// the rows and everything the persistence delete takes with them.
    async fn delete_row(
        &self,
        id: Uuid,
        row: &BaseItemEntity,
        kind: BaseItemKind,
        options: &DeleteOptions,
    ) -> Result<(), ServiceError> {
        // `children`: a folder's rows below it, whose metadata and extracted
        // data go with it (the persistence delete takes owned extras too).
        let closure = self.persistence.deletion_closure(&[id]).await?;
        let mut affected: Vec<&BaseItemEntity> = vec![row];
        affected.extend(recursive_children(row, &closure));
        // `GetMetadataPaths(item, children)` goes first (errors passed over),
        // then the files — the first path's failure stops the delete here,
        // with every row in place — then the extracted data
        // (`DeleteExternalItemFiles`, `:597-602`), then the rows (`:604`).
        if let Some(item_data) = &self.item_data {
            item_data.delete_metadata_folders(&affected).await;
        }
        if options.delete_file_location {
            self.delete_item_files(id, row, kind).await?;
        }
        if let Some(item_data) = &self.item_data {
            // An explicit delete takes the trickplay folder beside the media
            // whoever else names that file, as upstream's does.
            item_data.delete_extracted_data(&affected, &|_| false).await;
        }
        let removed = self.persistence.delete_items(&[id]).await?;
        // `ItemRemoved` (LibraryChangedNotifier): the item, then everything
        // the delete took with it, which have no rows left to read.
        if let Some(changed) = &self.changed {
            let others: Vec<Uuid> = removed.into_iter().filter(|r| *r != id).collect();
            changed.record_removed_subtree(row, &others);
        }
        Ok(())
    }

    /// The libraries with their locations, and the protected folders
    /// ([`crate::item_deletion::ProtectedPaths`]) they and the data
    /// directory make — each folder as stored and expanded.
    async fn delete_guard(
        &self,
    ) -> Result<
        (
            Vec<ferrofin_traits::persistence::LibraryLocations>,
            crate::item_deletion::ProtectedPaths,
        ),
        ServiceError,
    > {
        let libraries = self.persistence.library_locations().await?;
        let locations: Vec<String> = libraries
            .iter()
            .flat_map(|library| &library.locations)
            .flat_map(|location| [self.expand_path(location), location.clone()])
            .collect();
        let folders = crate::item_deletion::PROTECTED_DATA_FOLDERS
            .iter()
            .flat_map(|folder| [self.expand_path(folder), (*folder).to_owned()]);
        let protected = crate::item_deletion::ProtectedPaths::new(locations, folders);
        Ok((libraries, protected))
    }

    /// Whether a by-name row is stored at its kind's folder
    /// ([`crate::item_deletion::BY_NAME_FOLDERS`]) or above it, as one whose
    /// name leaves no folder name of its own (`...`) is: deleting it would
    /// take the folder of every other item of its kind. Upstream's does
    /// (measured on 12.4, gl-2218); here it is refused.
    fn is_by_name_folder_root(&self, row: &BaseItemEntity) -> bool {
        let Some(stored) = row.path.as_deref().filter(|p| !p.is_empty()) else {
            return false;
        };
        let roots = crate::item_deletion::ProtectedPaths::new(
            crate::item_deletion::BY_NAME_FOLDERS
                .iter()
                .flat_map(|folder| [self.expand_path(folder), (*folder).to_owned()]),
            Vec::new(),
        );
        roots.covers(stored) || roots.covers(&self.expand_path(stored))
    }

    /// Refuses a delete before anything is written — no row, no file:
    ///
    /// - an item whose path is a protected folder — a library location, a
    ///   folder above one, the collections or playlists folder — is never
    ///   deleted (`401`, as a refused `CanDelete`; a divergence from
    ///   upstream, [`crate::item_deletion::ProtectedPaths`]);
    /// - with `delete_file_location`, an item in a library of which no full
    ///   scan by this scanner has gone over every stored row yet
    ///   ([`crate::library_scan::LIBRARY_LAYOUT_GENERATION`]): its row may be
    ///   one an older build stored in a shape that names more than the item
    ///   (1.3.x kept a music library's own folder as an album), so its files
    ///   are not deleted by it until a scan has gone over the library. The
    ///   refusal is a [`ServiceError::Conflict`] (`409`): the request is
    ///   sound and the user may make it, but the library must be scanned
    ///   first. Upstream has no such state; its refusals are `401` (the user
    ///   may not — jellyfin-web reads it as a lost session) and `403`
    ///   (account policy), neither of which says "scan, then retry".
    ///   Collections and playlists are the server's own containers, never
    ///   scanned, and an item outside every library (a recording) is not
    ///   held back;
    /// - with `delete_file_location`, an item whose delete paths
    ///   ([`crate::item_deletion::delete_paths`]) name a protected folder —
    ///   a video wrongly stored as not mixed at a library's root names the
    ///   library's own folder — is refused as an item whose own path is one
    ///   (`401`), here rather than at the file delete, which runs after the
    ///   metadata folders are gone.
    async fn check_delete_allowed(
        &self,
        row: &BaseItemEntity,
        kind: BaseItemKind,
        options: &DeleteOptions,
    ) -> Result<(), ServiceError> {
        let Some(stored) = row.path.as_deref().filter(|p| !p.is_empty()) else {
            return Ok(());
        };
        let path = self.expand_path(stored);
        let (libraries, protected) = self.delete_guard().await?;
        if protected.covers(stored) || protected.covers(&path) {
            return Err(ServiceError::unauthorized("Unauthorized access"));
        }
        if !options.delete_file_location || !crate::media_info_resolver::is_file_protocol(&path) {
            return Ok(());
        }
        if !matches!(kind, BaseItemKind::BoxSet | BaseItemKind::Playlist) {
            let unscanned = libraries.iter().find(|library| {
                library.scanned_by.as_deref()
                    != Some(crate::library_scan::LIBRARY_LAYOUT_GENERATION)
                    && library.locations.iter().any(|location| {
                        crate::library_scan::path_is_under(&path, &self.expand_path(location))
                    })
            });
            if let Some(library) = unscanned {
                return Err(ServiceError::Conflict(format!(
                    "library {} has not been scanned by this version of the server yet; \
                     scan it, then delete the item again",
                    library.id
                )));
            }
        }
        // A channel item has no files to delete (`delete_item_files`).
        let channel = row
            .channel_id
            .as_deref()
            .and_then(|c| Uuid::parse_str(c).ok())
            .is_some_and(|c| !c.is_nil());
        if channel {
            return Ok(());
        }
        let listing_failed = |e: &dyn std::fmt::Display| {
            ServiceError::Backend(format!("listing item {}'s delete paths: {e}", row.id))
        };
        let owned = row.clone();
        let names_protected = tokio::task::spawn_blocking(move || {
            crate::item_deletion::delete_paths(&owned, kind, &path).map(|paths| {
                paths
                    .iter()
                    .any(|target| protected.covers(&target.path.to_string_lossy()))
            })
        })
        .await
        .map_err(|e| listing_failed(&e))?
        .map_err(|e| listing_failed(&e))?;
        if names_protected {
            return Err(ServiceError::unauthorized("Unauthorized access"));
        }
        Ok(())
    }

    /// `DeleteItem` of a primary video (no `PrimaryVersionId`, owned by
    /// nothing; `LibraryManager.cs:461-537`): its versions — local first,
    /// then linked by `SortName` — whose files are gone are deleted (their
    /// rows only), and the first remaining one takes its place
    /// ([`ItemPersistenceService::promote_version`]): the old primary's
    /// playlist and collection entries move to it
    /// (`RerouteLinkedChildReferencesAsync`), and the deletion that follows
    /// no longer reaches it or the other versions through `OwnerId`. Stacked
    /// parts and extras stay owned by the old primary and go with it.
    ///
    /// Promotion comes before any file is deleted, as upstream: deleting a
    /// primary not in a mixed folder then removes its whole folder — the
    /// promoted version's file included — and the next scan removes that
    /// row, its file gone. (Not while a recording is written in that folder:
    /// the folder stays, and the promoted version with it.)
    ///
    /// One divergence: upstream counts a version as gone when
    /// `FileExists(Path)` is false, which is also the case for a DVD or
    /// Blu-ray rip (a folder), whose row it then deletes; here a version
    /// whose path exists as a file or a folder is kept.
    async fn promote_alternate_version(
        &self,
        id: Uuid,
        primary: &BaseItemEntity,
    ) -> Result<(), ServiceError> {
        let links = self.persistence.version_links(id).await?;
        if links.is_empty() {
            return Ok(());
        }
        let local: std::collections::HashSet<Uuid> = links
            .iter()
            .filter(|(_, child_type)| *child_type == 2)
            .map(|(child, _)| *child)
            .collect();
        // `GetLocalAlternateVersionIds(video)` in `SortOrder`, then
        // `GetLinkedAlternateVersions(video)` (existing videos, by
        // `SortName`), distinct, each `GetItemById(...).OfType<Video>()`.
        let mut ordered: Vec<BaseItemEntity> = Vec::new();
        let mut linked: Vec<BaseItemEntity> = Vec::new();
        for &(child, child_type) in &links {
            if child == id {
                continue;
            }
            let Some(version) = self.items.retrieve_item(child).await? else {
                continue;
            };
            let is_video = crate::item_type_lookup::kind_from_type_name(&version.type_)
                .is_some_and(crate::kinds::is_video);
            if !is_video {
                continue;
            }
            if child_type == 2 {
                ordered.push(version);
            } else {
                linked.push(version);
            }
        }
        linked.sort_by(|a, b| a.sort_name.cmp(&b.sort_name));
        for version in linked {
            if !ordered.iter().any(|known| known.id == version.id) {
                ordered.push(version);
            }
        }
        let mut remaining: Vec<BaseItemEntity> = Vec::new();
        for version in ordered {
            let gone = match version.path.as_deref().filter(|p| !p.is_empty()) {
                Some(path) => tokio::fs::metadata(self.expand_path(path)).await.is_err(),
                None => false,
            };
            if gone {
                // "Deleting missing alternate version": its row, no files.
                let Ok(missing) = Uuid::parse_str(&version.id) else {
                    continue;
                };
                tracing::info!(item_id = %missing, "deleting a missing alternate version");
                let missing_kind = crate::item_type_lookup::kind_from_type_name(&version.type_)
                    .unwrap_or(BaseItemKind::Video);
                self.delete_row(missing, &version, missing_kind, &DeleteOptions::default())
                    .await?;
            } else {
                remaining.push(version);
            }
        }
        let Some((first, rest)) = remaining.split_first() else {
            return Ok(());
        };
        let Ok(new_primary) = Uuid::parse_str(&first.id) else {
            return Ok(());
        };
        let new_path = first.path.as_deref().unwrap_or_default();
        let promotion = ferrofin_traits::persistence::VersionPromotion {
            old_primary: id,
            new_primary,
            local_versions: crate::video_versions::local_alternate_versions(
                primary.data.as_deref(),
            )
            .into_iter()
            .filter(|p| !ferrofin_util::string_extensions::equals_ordinal_ignore_case(p, new_path))
            .collect(),
            others: rest
                .iter()
                .filter_map(|other| Uuid::parse_str(&other.id).ok())
                .map(|other| (other, local.contains(&other)))
                .collect(),
        };
        tracing::info!(
            item_id = %id,
            new_primary = %new_primary,
            versions = rest.len() + 1,
            "promoting an alternate version of a deleted primary"
        );
        self.persistence.promote_version(&promotion).await?;
        if let Some(linked) = &self.linked_children {
            linked.reroute_linked_children(id, new_primary).await?;
        }
        Ok(())
    }

    /// Marks the file of each playlist and box set among `items` as out of date
    /// until the save that ends their edit has written it (gl-2318). Before
    /// the edit's first write, as an edit is stored in several transactions; one
    /// that then fails costs one more write of the file.
    async fn mark_container_files(&self, items: &[BaseItemEntity]) -> Result<(), ServiceError> {
        for item in items {
            if let Some(BaseItemKind::Playlist | BaseItemKind::BoxSet) =
                BaseItemKind::from_stored_type_name(&item.type_)
                && let Ok(id) = Uuid::parse_str(&item.id)
            {
                self.persistence.mark_container_file_stale(id).await?;
            }
        }
        Ok(())
    }

    /// `DeleteItem` of an alternate version (`LibraryManager.cs:539-552`):
    /// its playlist and collection entries move to its primary
    /// (`RerouteLinkedChildReferencesAsync`), and the primary no longer
    /// lists it ([`ItemPersistenceService::drop_version`]) and is saved.
    async fn detach_alternate_version(
        &self,
        id: Uuid,
        version: &BaseItemEntity,
        primary: Uuid,
    ) -> Result<(), ServiceError> {
        if let Some(linked) = &self.linked_children {
            linked.reroute_linked_children(id, primary).await?;
        }
        self.persistence
            .drop_version(primary, id, version.path.as_deref())
            .await?;
        self.save_relinked(&[primary]).await
    }
}

/// `DeleteItem`'s `children`: `item.IsFolder ? GetRecursiveChildren(false) :
/// []` — the rows below `item` by `ParentId`, out of its deletion `closure`
/// (whose order puts each row after its parent).
fn recursive_children<'a>(
    item: &BaseItemEntity,
    closure: &'a [BaseItemEntity],
) -> Vec<&'a BaseItemEntity> {
    if !item.is_folder {
        return Vec::new();
    }
    let mut below: std::collections::HashSet<&str> = std::collections::HashSet::new();
    below.insert(item.id.as_str());
    let mut children = Vec::new();
    for row in closure {
        if row.id != item.id
            && row
                .parent_id
                .as_deref()
                .is_some_and(|parent| below.contains(parent))
        {
            below.insert(row.id.as_str());
            children.push(row);
        }
    }
    children
}

#[async_trait]
impl crate::library_monitor::LibraryScanTrigger for FerrofinLibraryManager {
    async fn queue_scan_paths(
        &self,
        paths: Vec<String>,
        trigger: ScanTrigger,
    ) -> Result<(), ServiceError> {
        // The monitor's settled change batch (the watcher, the Radarr/Sonarr
        // webhooks): each path's `ChangedExternally` refresh, scoped to the
        // item it refreshes (`FileRefresher.cs:135-208`).
        self.spawn_scan(ScanRequest::changed(paths, trigger));
        Ok(())
    }
}

/// `BaseItem.ContainingFolderPath` with its overrides:
/// - the item's own path for a by-name item and a Live TV program (`Genre.cs`,
///   `MusicGenre.cs`, `MusicArtist.cs`, `Person.cs`, `Studio.cs`, `Year.cs`,
///   `LiveTvProgram.cs`);
/// - for a playlist, the directory of a playlist file, else its own path
///   (`Playlist.cs`: `IsPlaylistFile` is a path with an extension where no
///   directory is);
/// - else a folder's own path, and for a video `Video.ContainingFolderPath`'s
///   rules ([`crate::video_versions::containing_folder_path_at`]: a disc rip's
///   own folder, a stack's first part's directory), else the file's directory.
///
/// `path` is the item's path with Jellyfin's `%MetadataPath%`/`%AppDataPath%`
/// tokens expanded, as upstream's `BaseItem.Path` is. `None` where the path
/// has no parent directory: `/`, where .NET's `GetDirectoryName` is `null`,
/// or a bare file name, where it is empty (a name upstream's next save drops
/// as blank anyway).
async fn containing_folder_path(item: &BaseItemEntity, path: &str) -> Option<String> {
    let parent = || {
        std::path::Path::new(path)
            .parent()
            .and_then(std::path::Path::to_str)
            .filter(|folder| !folder.is_empty())
            .map(str::to_owned)
    };
    match BaseItemKind::from_stored_type_name(&item.type_) {
        Some(
            BaseItemKind::Genre
            | BaseItemKind::MusicGenre
            | BaseItemKind::MusicArtist
            | BaseItemKind::Person
            | BaseItemKind::Studio
            | BaseItemKind::Year
            | BaseItemKind::TvProgram
            | BaseItemKind::LiveTvProgram,
        ) => return Some(path.to_owned()),
        Some(BaseItemKind::Playlist) => {
            // `Path.HasExtension`: a dot in the file name with something after it.
            let name = path.rsplit('/').next().unwrap_or(path);
            let has_extension = name.rfind('.').is_some_and(|dot| dot + 1 < name.len());
            let is_file = has_extension
                && !tokio::fs::metadata(path)
                    .await
                    .is_ok_and(|metadata| metadata.is_dir());
            return if is_file {
                parent()
            } else {
                Some(path.to_owned())
            };
        }
        _ => {}
    }
    Some(crate::video_versions::containing_folder_path_at(item, path))
        .filter(|folder| !folder.is_empty())
}

impl FerrofinLibraryManager {
    /// `SwapImagesAsync` for chapters: `GetImageInfo(Chapter, index)` reads each
    /// chapter's image (`ChapterManager.GetChapter`, by `ChapterIndex`), and the
    /// two files are exchanged. Each chapter keeps its `ImageDateModified`, so
    /// its tag: upstream dates only the infos it read, which nothing saves.
    /// Returns whether the files were exchanged.
    async fn swap_chapter_images(
        &self,
        item_id: Uuid,
        index1: i32,
        index2: i32,
    ) -> Result<bool, ServiceError> {
        let Some(chapters) = &self.chapters else {
            return Ok(false);
        };
        let image_path = |chapter: Option<ferrofin_db::entities::base_items::ChapterEntity>| {
            chapter
                .and_then(|chapter| chapter.image_path)
                .filter(|path| !path.is_empty())
        };
        let (Some(path1), Some(path2)) = (
            image_path(chapters.get_chapter(item_id, index1).await?),
            image_path(chapters.get_chapter(item_id, index2).await?),
        ) else {
            return Ok(false);
        };
        // `!info.IsLocalFile` on either side: "Not supported yet". One file
        // under both has nothing to exchange, as for the item's own images.
        if !ferrofin_traits::options::ItemImageInfo::is_local_path(&path1)
            || !ferrofin_traits::options::ItemImageInfo::is_local_path(&path2)
            || path1 == path2
        {
            return Ok(false);
        }
        crate::item_repository::swap_image_files_dated(path1, path2).await?;
        Ok(true)
    }

    /// Tells the running scan, if any, that `ids` were just edited, so it
    /// reads them again before it saves them ([`ScanQueue::record_edited`]).
    fn edited(&self, ids: impl IntoIterator<Item = Uuid>) {
        lock_queue(&self.scan_queue).record_edited(ids);
    }

    /// Saves the videos whose version links changed, in order: `DateLastSaved`
    /// (the Etag) and `ItemUpdated`, not upstream's whole
    /// `UpdateToRepositoryAsync(ItemUpdateType.MetadataEdit)`, whose metadata
    /// savers and image measurements have nothing new to write (owner decision
    /// 2026-12-23 for a merge and a split; a version's delete follows them).
    /// One that fails keeps none of the others from being saved; the first
    /// error is returned.
    async fn save_relinked(&self, videos: &[Uuid]) -> Result<(), ServiceError> {
        let mut saved = Ok(());
        for &video in videos {
            saved = saved.and(self.persistence.touch_item_updated(video).await.map(drop));
        }
        saved
    }

    /// The video `version` is a version of, when that video heads its group
    /// (no version itself) in `version`'s library: the library holding both
    /// by [`owning_library`](ferrofin_model::entities_media::owning_library),
    /// else, with neither in one, the same `TopParentId`.
    async fn version_head_in_library(
        &self,
        version: &BaseItemEntity,
    ) -> Result<Option<String>, ServiceError> {
        let Some(head) = version.primary_version_id.as_deref() else {
            return Ok(None);
        };
        let head = match Uuid::parse_str(head) {
            Ok(id) => self.items.retrieve_item(id).await?,
            Err(_) => None,
        };
        let Some(head) = head.filter(|head| {
            head.primary_version_id.is_none()
                && crate::item_type_lookup::kind_from_type_name(&head.type_)
                    .is_some_and(crate::kinds::is_video)
        }) else {
            return Ok(None);
        };
        let folders = self.configured_libraries().await?;
        let library = |item: &BaseItemEntity| {
            ferrofin_model::entities_media::owning_library(
                &folders,
                item.top_parent_id.as_deref(),
                item.path.as_deref(),
            )
        };
        let same = match (library(&head), library(version)) {
            (Some(a), Some(b)) => std::ptr::eq(a, b),
            (None, None) => head.top_parent_id == version.top_parent_id,
            _ => false,
        };
        Ok(same.then_some(head.id))
    }

    /// [`containing_folder_path`] of `item`, its stored path expanded; `None`
    /// for an item without a path.
    async fn item_containing_folder(&self, item: &BaseItemEntity) -> Option<String> {
        let path = self.expand_path(item.path.as_deref()?);
        containing_folder_path(item, &path).await
    }

    /// `LibraryManager.GetConfiguredContentType(item, inheritConfiguredPath: false)`:
    /// a `CollectionFolder`'s own collection type, else the override `overrides`
    /// sets for `item`'s containing folder exactly.
    async fn configured_content_type(
        &self,
        item: &BaseItemEntity,
        overrides: &[ferrofin_model::dto::NameValuePair],
        libraries: &[ferrofin_model::entities_media::VirtualFolderInfo],
    ) -> Option<CollectionType> {
        // Of upstream's `ICollectionFolder`s only a library's `CollectionFolder`
        // can be a library item or one of its parents; the playlists folder
        // never is.
        if BaseItemKind::from_stored_type_name(&item.type_) == Some(BaseItemKind::CollectionFolder)
        {
            return libraries
                .iter()
                .find(|library| library.is_collection_folder(&item.id))
                .and_then(|library| library.collection_type)
                .and_then(CollectionTypeOptions::collection_type);
        }
        ferrofin_model::content_type_overrides::content_type_override(
            overrides,
            &self.item_containing_folder(item).await?,
            false,
        )
    }

    /// `ServerConfiguration.ContentTypes`: none without a configuration.
    async fn content_type_overrides(
        &self,
    ) -> Result<Vec<ferrofin_model::dto::NameValuePair>, ServiceError> {
        match &self.dashboard_configuration {
            Some(config) => Ok(config.configuration().await?.content_types.clone()),
            None => Ok(Vec::new()),
        }
    }

    /// The configured libraries: none without a virtual-folder manager.
    async fn configured_libraries(
        &self,
    ) -> Result<Arc<[ferrofin_model::entities_media::VirtualFolderInfo]>, ServiceError> {
        match &self.virtual_folders {
            Some(folders) => folders.library_folders().await,
            None => Ok(Arc::from([])),
        }
    }

    /// `BaseItem.GetParents()`: the rows up `item`'s `ParentId` chain, its
    /// parent first, ending where a parent is missing, or where the chain
    /// comes back to a row already on it (a cycle in stored rows).
    async fn parents_of(&self, item: &BaseItemEntity) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let mut parents: Vec<BaseItemEntity> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.extend(Uuid::parse_str(&item.id));
        let mut next = item.parent_id.clone();
        while let Some(id) = next
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .filter(|id| !id.is_nil() && seen.insert(*id))
        {
            let Some(parent) = self.items.retrieve_item(id).await? else {
                break;
            };
            next.clone_from(&parent.parent_id);
            parents.push(parent);
        }
        Ok(parents)
    }
}

#[async_trait]
impl LibraryManager for FerrofinLibraryManager {
    async fn get_item_by_id(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
        if id.is_nil() {
            return Ok(None);
        }
        self.items.retrieve_item(id).await
    }

    /// The trait's lookup-then-check, with the item and its chain read together
    /// (`ItemVisibility::visible_item`).
    async fn get_item_by_id_for_user(
        &self,
        id: Uuid,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        let Some(user) = user else {
            return self.get_item_by_id(id).await;
        };
        match &self.visibility {
            Some(visibility) => visibility.visible_item(id, user).await,
            None => match self.get_item_by_id(id).await? {
                None => Ok(None),
                Some(item) => self
                    .is_item_visible_standalone(&item, user)
                    .await
                    .map(|visible| visible.then_some(item)),
            },
        }
    }

    /// [`Self::get_item_by_id_for_user`], with the chain its one read returned
    /// ([`crate::item_visibility::ItemVisibility::visible_item_with_chain`]); without a
    /// user or a visibility service, [`Self::get_item_by_id_for_user`]'s answer and no chain.
    async fn get_item_by_id_for_user_with_chain(
        &self,
        id: Uuid,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
    ) -> Result<Option<(BaseItemEntity, Vec<BaseItemEntity>)>, ServiceError> {
        match (user, &self.visibility) {
            (Some(user), Some(visibility)) => visibility.visible_item_with_chain(id, user).await,
            _ => Ok(self
                .get_item_by_id_for_user(id, user)
                .await?
                .map(|item| (item, Vec::new()))),
        }
    }

    async fn containing_folder_path(&self, item: &BaseItemEntity) -> Option<String> {
        self.item_containing_folder(item).await
    }

    async fn get_inherited_content_type(
        &self,
        item: &BaseItemEntity,
    ) -> Result<Option<CollectionType>, ServiceError> {
        let libraries = self.configured_libraries().await?;
        let parents = self.parents_of(item).await?;
        // `GetTopFolderContentType`: the library holding the top folder, the
        // item's last parent below the `AggregateFolder` (or the item itself).
        let top = parents
            .iter()
            .take_while(|parent| {
                BaseItemKind::from_stored_type_name(&parent.type_)
                    != Some(BaseItemKind::AggregateFolder)
            })
            .last()
            .unwrap_or(item);
        // A location matches ignoring one trailing separator: Ferrofin
        // stores a location folder's path trimmed, where upstream's row and
        // `PhysicalLocations` share one spelling.
        let top_type = libraries
            .iter()
            .filter(|library| {
                library.is_collection_folder(&top.id)
                    || top.path.as_deref().is_some_and(|path| {
                        library.locations.iter().any(|location| {
                            ferrofin_model::content_type_overrides::paths_equal(location, path)
                        })
                    })
            })
            .find_map(|library| {
                library
                    .collection_type
                    .and_then(CollectionTypeOptions::collection_type)
            });
        if top_type.is_some() {
            return Ok(top_type);
        }
        // `item.GetParents().Select(GetConfiguredContentType).LastOrDefault(…)`:
        // the parent farthest from the item that has a configured type.
        let overrides = self.content_type_overrides().await?;
        let mut farthest = None;
        for parent in &parents {
            if let Some(configured) = self
                .configured_content_type(parent, &overrides, &libraries)
                .await
            {
                farthest = Some(configured);
            }
        }
        Ok(farthest)
    }

    async fn get_configured_content_type(
        &self,
        item: &BaseItemEntity,
    ) -> Result<Option<CollectionType>, ServiceError> {
        let libraries = self.configured_libraries().await?;
        let overrides = self.content_type_overrides().await?;
        Ok(self
            .configured_content_type(item, &overrides, &libraries)
            .await)
    }

    async fn build_access_filter(
        &self,
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<Option<InternalItemsQuery>, ServiceError> {
        self.items.build_access_filter(user).await
    }

    async fn is_item_visible(
        &self,
        item: &BaseItemEntity,
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<bool, ServiceError> {
        let service = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
        Ok(service
            .visible(std::slice::from_ref(item), user, false)
            .await?[0])
    }

    async fn filter_visible_items(
        &self,
        items: Vec<BaseItemEntity>,
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let service = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
        let visible = service.visible(&items, user, false).await?;
        Ok(items
            .into_iter()
            .zip(visible)
            .filter_map(|(item, visible)| visible.then_some(item))
            .collect())
    }

    async fn is_item_visible_standalone(
        &self,
        item: &BaseItemEntity,
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<bool, ServiceError> {
        let service = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
        Ok(service
            .visible(std::slice::from_ref(item), user, true)
            .await?[0])
    }

    async fn get_visible_item_ids(
        &self,
        ids: &[Uuid],
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if self.visibility.is_none() {
            return Err(ServiceError::backend("item visibility is not configured"));
        }
        let rows = self.items.retrieve_items(ids).await?;
        let visible: std::collections::HashSet<_> = self
            .filter_visible_items_standalone(rows, user)
            .await?
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        Ok(ids
            .iter()
            .copied()
            .filter(|id| visible.contains(id))
            .collect())
    }

    async fn filter_visible_items_standalone(
        &self,
        items: Vec<BaseItemEntity>,
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        if items.is_empty() {
            return Ok(items);
        }
        let service = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
        let visible = service.visible(&items, user, true).await?;
        Ok(items
            .into_iter()
            .zip(visible)
            .filter(|(row, visible)| {
                *visible
                    && Uuid::parse_str(&row.id)
                        .is_ok_and(|id| !id.is_nil() && id != PLACEHOLDER_ITEM_ID)
            })
            .map(|(row, _)| row)
            .collect())
    }

    async fn get_parentally_allowed_item_ids(
        &self,
        ids: &[Uuid],
        user: &ferrofin_db::entities::users::UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let service = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
        // `Person.IsVisible` skips the allowed tags.
        let skip_allowed_tags = true;
        // No rule of the check is on for this user, so every row would pass: read none.
        if !service.parental_can_reject(user, skip_allowed_tags).await? {
            return Ok(ids.to_vec());
        }
        let rows = self.items.retrieve_items(ids).await?;
        let allowed: std::collections::HashSet<Uuid> = rows
            .iter()
            .zip(
                service
                    .parentally_allowed(&rows, user, skip_allowed_tags)
                    .await?,
            )
            .filter(|(_, allowed)| *allowed)
            .filter_map(|(row, _)| Uuid::parse_str(&row.id).ok())
            .collect();
        Ok(ids
            .iter()
            .copied()
            .filter(|id| allowed.contains(id))
            .collect())
    }

    async fn get_ancestors(
        &self,
        item_id: Uuid,
    ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
        self.items.get_ancestor_chain(item_id).await
    }

    async fn get_item_images(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
        if item_id.is_nil() {
            return Ok(Vec::new());
        }
        self.items.get_image_infos(item_id).await
    }

    async fn get_item_images_to_serve(
        &self,
        item_id: Uuid,
    ) -> Result<ferrofin_traits::options::ItemImagesToServe, ServiceError> {
        if item_id.is_nil() {
            return Ok(ferrofin_traits::options::ItemImagesToServe::default());
        }
        self.items.get_image_infos_to_serve(item_id).await
    }

    async fn get_chapter_image(
        &self,
        item_id: Uuid,
        index: i32,
    ) -> Result<Option<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
        let Some(chapters) = &self.chapters else {
            return Ok(None);
        };
        let Ok(index) = usize::try_from(index) else {
            return Ok(None);
        };
        // Chapters come back in position order, which is the index clients
        // address them by (upstream `ChapterManager.GetChapter(id, index)`).
        let rows = chapters.get_chapters(item_id).await?;
        let Some(chapter) = rows.into_iter().nth(index) else {
            return Ok(None);
        };
        let Some(path) = chapter.image_path.filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        Ok(Some(ferrofin_traits::options::ItemImageInfo {
            path,
            image_type: ferrofin_model::entities::ImageType::Chapter,
            // `GetValueOrDefault()` upstream: a NULL date is `MinValue`, the
            // same date the chapter's DTO tag is computed from.
            date_modified: chapter
                .image_date_modified
                .unwrap_or_else(ferrofin_model::json::datetime::dotnet_min),
            width: 0,
            height: 0,
            blur_hash: None,
        }))
    }

    async fn swap_images(
        &self,
        item_id: Uuid,
        image_type: ImageType,
        index1: i32,
        index2: i32,
    ) -> Result<bool, ServiceError> {
        // Only backdrops and chapters may hold multiple images and thus be
        // reordered; any other type is a bad request (C# `AllowsMultipleImages`
        // guard throwing `ArgumentException` → 400).
        if !image_type_allows_multiple(image_type) {
            return Err(ServiceError::invalid_input(
                "The change index operation is only applicable to backdrops and chapters",
            ));
        }
        let swapped = if image_type == ImageType::Chapter {
            self.swap_chapter_images(item_id, index1, index2).await?
        } else {
            self.items
                .swap_item_images(item_id, image_type, index1, index2)
                .await?
        };
        // `SwapImagesAsync` saves the item (`UpdateToRepositoryAsync`), which
        // gives a primary's local versions its reordered images.
        if swapped {
            self.persistence
                .copy_metadata_to_owned_videos(&[item_id], true, false)
                .await?;
        }
        Ok(swapped)
    }

    async fn query_items(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        if let Some(result) = self.user_view_list_result(query).await? {
            return Ok(result);
        }
        if let Some(result) = self.folder_display_result(query).await? {
            return Ok(result);
        }
        self.items.get_items(query).await
    }

    async fn apply_user_view_builder(
        &self,
        query: &mut InternalItemsQuery,
        view: &BaseItemEntity,
    ) -> Result<(Option<BaseItemKind>, bool), ServiceError> {
        self.user_view_builder(query, view).await
    }

    async fn get_item_ids(&self, query: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError> {
        self.items.get_item_ids(query).await
    }

    async fn get_extra_owner_ids_batch(
        &self,
        items: &[BaseItemEntity],
    ) -> Result<HashMap<Uuid, Vec<Uuid>>, ServiceError> {
        // The snapshot, not `get_virtual_folders`: that rebuilds every library's
        // full listing (its image and existence reads included) for one option.
        let folders = if items.iter().any(|item| item.type_.ends_with(".Series")) {
            self.configured_libraries().await?
        } else {
            Arc::from([])
        };
        let grouped_series: Vec<Uuid> = items
            .iter()
            .filter(|item| {
                item.type_.ends_with(".Series")
                    && crate::item_persistence_service::series_key_scope(
                        &folders,
                        "",
                        item.top_parent_id.as_deref(),
                        item.path.as_deref(),
                        None,
                    )
                    .enable_automatic_series_grouping
            })
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect();
        self.items
            .get_extra_owner_ids_batch(items, &grouped_series)
            .await
    }

    async fn get_item_list(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.items.get_item_list(query).await
    }

    async fn get_episode_order_rows(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.items.get_episode_order_rows(query).await
    }

    fn empty_by_name_item(&self, kind: BaseItemKind) -> BaseItemEntity {
        BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::nil()),
            type_: crate::item_type_lookup::stored_type_name(kind)
                .unwrap_or_default()
                .to_owned(),
            ..BaseItemEntity::default()
        }
    }

    async fn find_named_item(
        &self,
        kind: BaseItemKind,
        name: &str,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        // The resolve half of `get_named_items` with the `CreateItemByName`
        // write left off — the slug branch of `GenresController` looks names up
        // and must not materialize a row for one that matches nothing.
        Ok(self
            .resolve_named_rows(kind, std::slice::from_ref(&name.trim().to_owned()))
            .await?
            .into_iter()
            .next()
            .flatten())
    }

    async fn get_named_items(
        &self,
        kind: BaseItemKind,
        names: &[String],
    ) -> Result<Vec<Option<BaseItemEntity>>, ServiceError> {
        let trimmed: Vec<String> = names.iter().map(|n| n.trim().to_owned()).collect();
        let mut resolved = self.resolve_named_rows(kind, &trimmed).await?;
        // `CreateItemByName<T>`: a by-name lookup MATERIALIZES the item
        // upstream (directory + row) rather than reporting it missing, so this
        // is the read path's write. Never done in `get_named_item_ids`: its
        // trait contract is that it creates no row, and read paths rely on it —
        // C# splits it the same way (`GetItemByNameId` derives,
        // `CreateItemByName` writes).
        self.create_missing_by_name(kind, &trimmed, &mut resolved)
            .await?;
        Ok(resolved)
    }

    async fn get_named_item(
        &self,
        kind: BaseItemKind,
        name: &str,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        // The single-name form of `get_named_items` — same CleanName match,
        // first row wins — so a `Year` lookup also materializes on demand.
        Ok(self
            .get_named_items(kind, std::slice::from_ref(&name.to_owned()))
            .await?
            .into_iter()
            .next()
            .flatten())
    }

    async fn get_user_root_folder(&self) -> Result<Option<BaseItemEntity>, ServiceError> {
        // `GetUserRootFolder()`: create the directory + row on first use, then
        // resolve it by its deterministic id. Without the provisioner wired
        // (unit tests) fall back to the persisted-row lookup.
        let Some(root) = &self.user_root else {
            let query = InternalItemsQuery {
                include_item_types: vec![BaseItemKind::UserRootFolder],
                ..InternalItemsQuery::default()
            };
            return Ok(self.items.get_item_list(&query).await?.into_iter().next());
        };
        let id = root.ensure().await?;
        self.items.retrieve_item(id).await
    }

    async fn get_named_item_ids(
        &self,
        kind: BaseItemKind,
        names: &[String],
    ) -> Result<Vec<Option<Uuid>>, ServiceError> {
        // Same resolution as `get_named_items` — same predicates, same sort
        // keys, same first-match-wins — over a two-column projection, because the
        // caller wants the id and nothing else. Which of two rows sharing a clean
        // name and a `SortName` wins rests on their tie order, which a narrower
        // projection can change (`get_item_id_clean_names`); this query (names,
        // one kind, no page, no user) plans alike under both. On a cast-heavy
        // page this is the difference between decoding one 72-column row per
        // credited name and decoding two columns. A `Person` is read by its
        // derived id (`GetPerson`), never by clean name.
        if kind == BaseItemKind::Person {
            return self.people.find_person_item_ids(names).await;
        }
        let trimmed: Vec<String> = names.iter().map(|n| n.trim().to_owned()).collect();
        let lookup: Vec<String> = trimmed.iter().filter(|n| !n.is_empty()).cloned().collect();
        if lookup.is_empty() {
            return Ok(vec![None; names.len()]);
        }
        let rows = self
            .items
            .get_item_id_clean_names(&InternalItemsQuery {
                names: lookup,
                include_item_types: vec![kind],
                ..InternalItemsQuery::default()
            })
            .await?;
        let mut by_clean: HashMap<String, String> = HashMap::new();
        for (id, clean) in rows {
            if let Some(clean) = clean {
                by_clean.entry(clean).or_insert(id);
            }
        }
        Ok(trimmed
            .into_iter()
            .map(|n| {
                if n.is_empty() {
                    None
                } else {
                    by_clean
                        .get(&crate::text_util::get_clean_value(&n))
                        .and_then(|id| Uuid::parse_str(id).ok())
                }
            })
            .collect())
    }

    async fn get_latest_item_list(
        &self,
        query: &InternalItemsQuery,
        collection_type: CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.items
            .get_latest_item_list(query, collection_type)
            .await
    }

    async fn update_items(
        &self,
        items: &[BaseItemEntity],
        _parent_id: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        if items.is_empty() {
            return Ok(());
        }
        let mut rated = items.to_vec();
        // C# re-derives `SortName` on every save of a loaded item: the mapper
        // sets `ForcedSortName` after `SortName` (`BaseItemMapper.cs:94-95`),
        // and that setter, like `Name`'s, nulls the cached key, so the save
        // reads the getter (`BaseItem.cs:540-561`). An edit of the name, the
        // sort title or an episode number re-keys the row; keeping the stored
        // key left it sorting and filtering under the old one.
        for item in &mut rated {
            settle_saved_sort_name(item);
        }
        if let Some(visibility) = &self.visibility {
            visibility.update_rating_scores(&mut rated).await?;
        }
        let items = rated.as_slice();
        self.mark_container_files(items).await?;
        self.persistence.save_items(items).await?;
        self.edited(
            items
                .iter()
                .filter_map(|item| Uuid::parse_str(&item.id).ok()),
        );
        // Re-index each item's genre/tag/studio/artist links: the filter
        // facets and by-name browses read `ItemValues`, not the row columns,
        // so a metadata edit that only saved the row was invisible to them
        // until the next full scan. Batched, as `UpdateOrInsertItems` saves
        // every item's values in its one transaction
        // (`ItemPersistenceService.cs:334`), but in chunks, so a cascade over
        // a large folder does not hold the single writer for all of it.
        let values: Vec<(Uuid, Vec<(i32, String)>)> = items
            .iter()
            .filter_map(|item| {
                let id = Uuid::parse_str(&item.id).ok()?;
                Some((id, crate::library_scan::item_values_of(item)))
            })
            .collect();
        for chunk in values.chunks(self.item_values_write_chunk) {
            self.persistence.save_item_values_for_items(chunk).await?;
        }
        // `Video.UpdateToRepositoryAsync` (`Video.cs:704-726`): a saved
        // primary's local versions take its metadata. Only a video whose
        // `Data` lists owned videos is asked — none of the others has any.
        let owners: Vec<Uuid> = items
            .iter()
            .filter(|item| crate::video_versions::owns_videos(item.data.as_deref()))
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect();
        if !owners.is_empty() {
            self.persistence
                .copy_metadata_to_owned_videos(&owners, true, false)
                .await?;
        }
        // No `ItemUpdated` hook here: `save_items` above is the repository save,
        // and the notifier is attached THERE so that every writer announces
        // itself, not just this one. Recording it again here would be a
        // duplicate the fold would have to drop.
        Ok(())
    }

    async fn update_item_rating(&self, mut item: BaseItemEntity) -> Result<(), ServiceError> {
        if let Some(visibility) = &self.visibility {
            visibility
                .update_rating_scores(std::slice::from_mut(&mut item))
                .await?;
        }
        self.persistence.update_rating(&item).await?;
        self.edited(Uuid::parse_str(&item.id).ok());
        Ok(())
    }

    fn item_edited(&self, item_id: Uuid) {
        self.edited([item_id]);
    }

    fn texts_too_long(
        &self,
        item: &BaseItemEntity,
        people: &[PeopleEntity],
        provider_ids: &[(String, String)],
    ) -> Vec<&'static str> {
        use ferrofin_providers::long_text::{FileNames, leave_out, leave_out_ids};
        let Some(limit) = self.persistence.indexed_text_limit() else {
            return Vec::new();
        };
        let (mut item, mut people) = (item.clone(), people.to_vec());
        settle_saved_sort_name(&mut item);
        // The cast of a kind that has none is not stored.
        let kind = crate::item_type_lookup::kind_from_type_name(&item.type_);
        let people = kind
            .is_some_and(crate::kinds::supports_people)
            .then_some(&mut people);
        let mut fields = leave_out(limit, &mut item, people, FileNames::default());
        if leave_out_ids(limit, &mut provider_ids.to_vec()) {
            fields.push("ProviderIds");
        }
        fields
    }

    async fn update_item_provider_ids(
        &self,
        item_id: Uuid,
        provider_ids: &[(String, String)],
    ) -> Result<(), ServiceError> {
        // `item.SetProviderIds(request.ProviderIds)` (v12.4
        // `ItemUpdateController.UpdateItem`): an assignment, not a merge, of the
        // pairs `TrySetProviderId` keeps. `replace_provider_ids` deletes the rows
        // the new set lacks and upserts the rest in one transaction.
        let provider_ids = ferrofin_providers::metadata_merge::set_provider_ids(
            provider_ids.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        );
        self.persistence
            .replace_provider_ids(item_id, &provider_ids)
            .await?;
        self.edited([item_id]);
        // The edit's save copies the new ids to the item's local versions
        // (`Video.UpdateToRepositoryAsync`); a non-owner has none to copy to.
        self.persistence
            .copy_metadata_to_owned_videos(&[item_id], true, false)
            .await?;
        Ok(())
    }

    async fn get_locked_fields_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<MetadataField>>, ServiceError> {
        self.persistence.locked_fields_for_items(item_ids).await
    }

    async fn update_item_locked_fields(
        &self,
        item_id: Uuid,
        field_ids: &[i32],
    ) -> Result<(), ServiceError> {
        self.persistence
            .replace_locked_fields(item_id, field_ids)
            .await?;
        self.edited([item_id]);
        Ok(())
    }

    async fn delete_item(&self, id: Uuid, options: &DeleteOptions) -> Result<(), ServiceError> {
        if id.is_nil() {
            return Err(ServiceError::invalid_input("item id can't be empty"));
        }
        // A refresh holds the item from its start to its last save
        // (`ProviderManager::lock_item_refresh`): it writes images into the
        // item's folder, and its save inserts a row that is gone. Wait it out,
        // and keep the next refresh, and an edit or its cascade
        // (`ProviderManager::lock_item_metadata`), off until the row and
        // folder are deleted, so none writes them back (gl-1577).
        // Upstream has the same window; its scan later drops the orphan.
        let _locks = match &self.providers {
            Some(providers) => Some((
                providers.lock_item_refresh(id).await,
                providers.lock_item_metadata(id).await,
            )),
            None => None,
        };
        let Some(row) = self.items.retrieve_item(id).await? else {
            // Already gone — deletion is idempotent.
            return Ok(());
        };
        // C# `LibraryController.DeleteItem`: `!item.CanDelete(user)` is a 401
        // "Unauthorized access". `item_deletion::can_delete` is the single
        // implementation of that rule, and the handler asks it; this kind
        // check is a backstop for a caller nobody asked. It keeps the user
        // root, the aggregate root, a library's collection folder, the views
        // and the playlists folder undeletable for every caller — with
        // `ParentId` a cascading foreign key, deleting the root would delete
        // every library and all of its items. A by-name item goes only when
        // the endpoints let an API key delete it (`allow_item_by_name`), as
        // upstream asks an API key nothing (gl-2218), and never one stored at
        // its kind's shared folder.
        let kind = crate::item_type_lookup::kind_from_type_name(&row.type_)
            .unwrap_or(BaseItemKind::Folder);
        let has_parent = row
            .parent_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok())
            .is_some_and(|p| !p.is_nil());
        let by_name = options.allow_item_by_name
            && crate::kinds::is_item_by_name(kind)
            && !self.is_by_name_folder_root(&row);
        if !crate::kinds::can_delete(kind, has_parent) && !by_name {
            return Err(ServiceError::unauthorized("Unauthorized access"));
        }
        // Before anything is written: a protected folder is never deleted,
        // and files go only where this scanner has been over the library.
        self.check_delete_allowed(&row, kind, options).await?;
        if crate::kinds::is_video(kind) {
            let version_of = row
                .primary_version_id
                .as_deref()
                .and_then(|p| Uuid::parse_str(p).ok())
                .filter(|p| !p.is_nil());
            let owned = row
                .owner_id
                .as_deref()
                .and_then(|p| Uuid::parse_str(p).ok())
                .is_some_and(|p| !p.is_nil());
            match version_of {
                None if !owned => self.promote_alternate_version(id, &row).await?,
                Some(primary) => self.detach_alternate_version(id, &row, primary).await?,
                None => {}
            }
        }
        self.delete_row(id, &row, kind, options).await
    }

    async fn merge_versions(&self, ids: &[Uuid]) -> Result<(), ServiceError> {
        let _links = self.version_links.lock().await;
        // Resolve each supplied id to a persisted row, dropping any that are
        // missing, then de-duplicate and order by id (C# `.OrderBy(i => i.Id)`).
        let mut items = Vec::new();
        for &id in ids {
            if let Some(row) = self.items.retrieve_item(id).await? {
                items.push(row);
            }
        }
        items.sort_by(|a, b| a.id.cmp(&b.id));
        // C# counts the entries `.OfType<Video>()` keeps, a repeated id once
        // for each time it is named, so `[A, A]` passes (`:192-196`).
        if items.len() < 2 {
            return Err(ServiceError::invalid_input(
                "please supply at least two videos to merge",
            ));
        }
        items.dedup_by(|a, b| a.id == b.id);
        // One video named twice is its own primary and no other is merged:
        // upstream links nothing and saves it alone (`:253-254`).
        if let [only] = items.as_slice() {
            let id = Uuid::parse_str(&only.id)
                .map_err(|_| ServiceError::invalid_input("malformed item id"))?;
            return self.save_relinked(&[id]).await;
        }

        // Pick the primary (`VideosController.MergeVersions`): the first item,
        // in id order, that already has several sources and is itself no
        // version (`MediaSourceCount > 1 && !PrimaryVersionId.HasValue`) —
        // a video with versions, local or merged, which here is a row that
        // points at it — else plain files before 3D and disc videos, then the
        // widest ([`crate::video_versions::preferred_primary_version`]).
        let ids: Vec<Uuid> = items
            .iter()
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect();
        let with_versions = self.items.get_items_by_primary_version_batch(&ids).await?;
        let has_versions = |item: &BaseItemEntity| {
            Uuid::parse_str(&item.id).is_ok_and(|id| with_versions.contains_key(&id))
        };
        let primary_index = items
            .iter()
            .position(|item| item.primary_version_id.is_none() && has_versions(item))
            .unwrap_or_else(|| crate::video_versions::preferred_primary_version(&items));
        // A version picked gives way to its group's head in its library, so
        // the others join that group; upstream hangs them under the version,
        // out of every listing (owner decision 2026-12-25, gl-2245).
        let primary_id = match self.version_head_in_library(&items[primary_index]).await? {
            Some(head) => head,
            None => items[primary_index].id.clone(),
        };

        // Link every non-primary item to the primary by pointer, and ensure the
        // primary itself is a standalone (its own pointer cleared). Targeted
        // single-column writes: the rows were loaded to *decide* the linkage,
        // and a full-row save would write their other columns back stale.
        let primary_uuid = Uuid::parse_str(&primary_id)
            .map_err(|_| ServiceError::invalid_input("malformed item id"))?;
        let merging: std::collections::HashSet<Uuid> = ids.iter().copied().collect();
        let mut changed: Vec<Uuid> = Vec::new();
        let written = async {
            for item in &items {
                let Ok(id) = Uuid::parse_str(&item.id) else {
                    continue;
                };
                if item.id == primary_id {
                    if item.primary_version_id.is_some() {
                        self.persistence.set_primary_version_id(id, None).await?;
                    }
                    continue;
                }
                if item.primary_version_id.as_deref() != Some(primary_id.as_str()) {
                    self.persistence
                        .set_primary_version_id(id, Some(primary_uuid))
                        .await?;
                    changed.push(id);
                }
                // Its playlist and collection entries now name the primary
                // (`RerouteLinkedChildReferencesAsync`, `LinkedChildrenService.
                // RerouteLinkedChildren`: a parent already listing the primary
                // drops the entry instead).
                if let Some(linked) = &self.linked_children {
                    linked.reroute_linked_children(id, primary_uuid).await?;
                }
                // Its own merged versions move to the primary
                // (`alternateVersionsOfPrimary.Add(linkedItem)`, `:238-244`), so
                // no version is left behind a version.
                for version in self.items.get_merged_version_ids(id).await? {
                    if version != primary_uuid && !merging.contains(&version) {
                        self.persistence
                            .set_primary_version_id(version, Some(primary_uuid))
                            .await?;
                        changed.push(version);
                        if !changed.contains(&id) {
                            changed.push(id);
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        // Saved once every link is written, or the writes failed: a retry
        // finds what was linked before the failure linked already. A merge
        // with nothing left to link may be that retry, after the saves
        // failed: it saves every video, as upstream always does (`:224`),
        // and the primary's other versions, which may have moved to it then.
        if written.is_ok() && changed.is_empty() {
            changed.extend(ids.iter().filter(|&&id| id != primary_uuid));
            let versions = self.items.get_merged_version_ids(primary_uuid).await?;
            changed.extend(versions.iter().filter(|id| !merging.contains(id)));
        }
        changed.push(primary_uuid);
        written.and(self.save_relinked(&changed).await)
    }

    async fn get_additional_parts(
        &self,
        video: &BaseItemEntity,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        // A method of `Video`; the controller answers `[]` for anything else.
        if !crate::item_type_lookup::kind_from_type_name(&video.type_)
            .is_some_and(crate::kinds::is_video)
        {
            return Ok(Vec::new());
        }
        // `GetAdditionalPartIds`: `GetNewItemId(path, typeof(Video))` per path.
        let ids: Vec<Uuid> = crate::video_versions::additional_parts(video.data.as_deref())
            .iter()
            .filter_map(|path| {
                crate::item_type_lookup::derive_item_id_with(
                    &self.id_derivation,
                    BaseItemKind::Video,
                    path,
                )
            })
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // `.Where(i => i is not null && (user is null || i.IsVisible(user)))`:
        // the stored parts, then — for a user — `BaseItem.IsVisible` (the
        // parent-browse rule, not the standalone one) for all of them at once.
        let mut parts = self.items.retrieve_items(&ids).await?;
        if let Some(user) = user
            && !parts.is_empty()
        {
            let service = self
                .visibility
                .as_ref()
                .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
            let visible = service.visible(&parts, user, false).await?;
            let mut visible = visible.into_iter();
            parts.retain(|_| visible.next().unwrap_or(false));
        }
        // `.OrderBy(i => i.SortName)` — a stable sort over the parts in their
        // `AdditionalParts` order, so parts sharing a sort name keep it.
        let position = |row: &BaseItemEntity| {
            Uuid::parse_str(&row.id)
                .ok()
                .and_then(|id| ids.iter().position(|p| *p == id))
                .unwrap_or(usize::MAX)
        };
        parts.sort_by_key(position);
        parts.sort_by(|a, b| a.sort_name.cmp(&b.sort_name));
        Ok(parts)
    }

    async fn remove_alternate_sources(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let _links = self.version_links.lock().await;
        let Some(item) = self.items.retrieve_item(item_id).await? else {
            return Err(ServiceError::not_found(format!("item {item_id}")));
        };

        // `VideosController.DeleteAlternateSources`: an item with no merged
        // versions of its own that is itself a version stands for its
        // primary's group.
        let mut primary_id = item_id;
        let mut merged = self.items.get_merged_version_ids(item_id).await?;
        if merged.is_empty()
            && let Some(pid) = item.primary_version_id.as_deref()
        {
            primary_id = Uuid::parse_str(pid)
                .map_err(|_| ServiceError::invalid_input("malformed PrimaryVersionId"))?;
            // `GetItemById<Video>(item.PrimaryVersionId.Value)`: a primary
            // that is gone or is no video is a 404, before anything changes.
            let is_video = self
                .items
                .retrieve_item(primary_id)
                .await?
                .is_some_and(|row| {
                    crate::item_type_lookup::kind_from_type_name(&row.type_)
                        .is_some_and(crate::kinds::is_video)
                });
            if !is_video {
                return Err(ServiceError::not_found(format!("video {primary_id}")));
            }
            merged = self.items.get_merged_version_ids(primary_id).await?;
        }

        // Clear the pointer of every merged version
        // (`GetLinkedAlternateVersions`), then the primary's own, so each
        // becomes a standalone version again, then save them all, which tells
        // clients the versions split. The primary is saved with nothing to
        // split too, as upstream does (`:169-171`). Only merged versions split:
        // the files the scan grouped with the primary (its local versions)
        // stay in the group. Targeted single-column writes — a full-row save
        // of the loaded copies would revert any column another writer
        // changed since the load.
        let mut changed: Vec<Uuid> = Vec::new();
        let written = async {
            for id in merged {
                self.persistence.set_primary_version_id(id, None).await?;
                changed.push(id);
            }
            if let Some(primary) = self.items.retrieve_item(primary_id).await?
                && primary.primary_version_id.is_some()
            {
                self.persistence
                    .set_primary_version_id(primary_id, None)
                    .await?;
            }
            Ok(())
        }
        .await;
        changed.push(primary_id);
        written.and(self.save_relinked(&changed).await)
    }

    async fn update_people(
        &self,
        item: &BaseItemEntity,
        people: &[PeopleEntity],
    ) -> Result<(), ServiceError> {
        // `if (!item.SupportsPeople) return;`
        if !crate::item_type_lookup::kind_from_type_name(&item.type_)
            .is_some_and(crate::kinds::supports_people)
        {
            return Ok(());
        }
        let Ok(item_id) = Uuid::parse_str(&item.id) else {
            return Ok(());
        };
        self.mark_container_files(std::slice::from_ref(item))
            .await?;
        self.people.update_people(item_id, people).await?;
        self.edited([item_id]);
        Ok(())
    }

    async fn get_people(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<Vec<PeopleEntity>, ServiceError> {
        Ok(self.people.get_people(query).await?.items)
    }

    async fn get_people_page(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<QueryResult<PeopleEntity>, ServiceError> {
        self.people.get_people(query).await
    }

    async fn get_people_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<PeopleEntity>>, ServiceError> {
        self.people.get_people_batch(item_ids).await
    }

    async fn get_people_names(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError> {
        self.people.get_people_names(query).await
    }

    async fn get_count(&self, query: &InternalItemsQuery) -> Result<i32, ServiceError> {
        self.counts.get_count(query).await
    }

    async fn get_item_counts(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<ItemCounts, ServiceError> {
        self.counts.get_item_counts(query).await
    }

    async fn get_genres(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        self.items.get_genres(query).await
    }

    async fn get_studios(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        self.items.get_studios(query).await
    }

    async fn get_artists(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        self.items.get_artists(query).await
    }

    async fn get_music_genres(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        self.items.get_music_genres(query).await
    }

    async fn get_album_artists(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError> {
        self.items.get_album_artists(query).await
    }

    async fn get_query_filters_legacy(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryFiltersLegacy, ServiceError> {
        self.items.get_query_filters_legacy(query).await
    }

    async fn get_distinct_years(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<i32>, ServiceError> {
        self.items.get_distinct_years(query).await
    }

    async fn get_tag_names(&self, query: &InternalItemsQuery) -> Result<Vec<String>, ServiceError> {
        self.items.get_tag_names(query).await
    }

    async fn get_media_stream_languages(
        &self,
        stream_type: MediaStreamType,
        query: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        self.items
            .get_media_stream_languages(query, stream_type)
            .await
    }

    async fn get_media_stream_languages_by_type(
        &self,
        stream_types: &[MediaStreamType],
        query: &InternalItemsQuery,
    ) -> Result<std::collections::HashMap<MediaStreamType, Vec<String>>, ServiceError> {
        self.items
            .get_media_stream_languages_by_type(query, stream_types)
            .await
    }

    async fn queue_library_scan(&self) -> Result<(), ServiceError> {
        self.queue_library_change_scan(ScanTarget::All);
        Ok(())
    }

    async fn queue_library_scan_scoped(&self, library_id: Uuid) -> Result<(), ServiceError> {
        self.queue_library_change_scan(ScanTarget::Library(library_id));
        Ok(())
    }

    async fn queue_refresh_scan(
        &self,
        target: ScanTarget,
        options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        if self.scanner.is_none() {
            // The trait's contract: the options cannot be honoured, and a
            // silent no-op would look like a refresh that ran.
            return Err(ServiceError::backend(
                "queue_refresh_scan needs a library scanner, which this library manager has none of",
            ));
        }
        // An item's own refresh and a folder's wait in the priority lane; a
        // by-name artist's has no folder to validate. A whole library's or
        // the root's, as large as a scan, queues like one, and so do the
        // library monitor's changed paths.
        let (lane, folder) = match &target {
            ScanTarget::Items(_) => (true, false),
            ScanTarget::Artist { path, folders, .. } => {
                (true, path.is_some() || !folders.is_empty())
            }
            ScanTarget::Paths(_) => (true, true),
            ScanTarget::All | ScanTarget::Library(_) | ScanTarget::Changed(_) => (false, false),
        };
        let request = ScanRequest {
            priority: lane,
            folder,
            ..ScanRequest::folder_refresh(target, options.clone())
        };
        self.spawn_scan(request);
        Ok(())
    }

    async fn run_refresh_scan(
        &self,
        target: ScanTarget,
        options: &MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        if self.scanner.is_none() {
            return Err(ServiceError::backend(
                "run_refresh_scan needs a library scanner, which this library manager has none of",
            ));
        }
        // Through the priority lane: it runs ahead of every queued scan, and
        // inside a running one between two of its items, so the caller waits
        // for about one item plus its own refresh — never a library scan. No
        // user waits for a folder's refresh that is no Identify (the scheduled
        // series refresh): a scan serves it only where it serves the item
        // menu's folder refresh.
        let request = ScanRequest {
            folder: options.search_result.is_none() && !matches!(target, ScanTarget::Items(_)),
            ..ScanRequest::item_refresh(target, options.clone())
        };
        self.run_scan(request, None).await
    }

    async fn queue_item_refresh(
        &self,
        item: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        match self.refresh_target(item).await? {
            // The aggregate root's refresh reaches more than the user root's.
            Some(ScanTarget::All)
                if self.scanner.is_some()
                    && BaseItemKind::from_stored_type_name(&item.type_)
                        == Some(BaseItemKind::AggregateFolder) =>
            {
                self.spawn_scan(ScanRequest {
                    aggregate: true,
                    ..ScanRequest::folder_refresh(ScanTarget::All, options.clone())
                });
                Ok(())
            }
            Some(target) => self.queue_refresh_scan(target, options).await,
            None => self.queue_provider_refresh(item, options).await,
        }
    }

    async fn refresh_item_metadata(
        &self,
        item: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        let Some(path) = item_refresh::refresh_scan_path(item) else {
            self.queue_provider_refresh(item, options).await?;
            return Ok(true);
        };
        self.run_refresh_scan(ScanTarget::Items(vec![path]), options)
            .await
    }

    async fn refresh_full_item(
        &self,
        item: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        if let Some(target) = item_refresh::identify_target(item)? {
            return self.run_refresh_scan(target, options).await;
        }
        self.providers()?
            .refresh_full_item(item_refresh::item_id(item)?, options)
            .await?;
        Ok(true)
    }

    async fn run_library_scan(
        &self,
        trigger: ScanTrigger,
        progress: Option<ScanProgressSink>,
    ) -> Result<bool, ServiceError> {
        // A scan of every library that starts now covers each library change
        // asked for before it.
        lock_requested(&self.requested_scans).clear();
        // The scan runs on the queue's worker; this future only waits for it.
        self.run_scan(ScanRequest::defaults(trigger, ScanTarget::All), progress)
            .await
    }

    async fn run_requested_library_scans(
        &self,
        progress: Option<ScanProgressSink>,
    ) -> Result<bool, ServiceError> {
        let mut requested = std::mem::take(&mut *lock_requested(&self.requested_scans));
        if requested.contains(&ScanTarget::All) {
            requested = vec![ScanTarget::All];
        }
        // Nothing left: a scan of every library started since took them.
        let count = u32::try_from(requested.len()).unwrap_or(u32::MAX);
        let mut failed = None;
        for (index, target) in (0u32..).zip(requested) {
            // The run's progress is the scans' in turn, each an equal share.
            let share = progress.clone().map(|sink| -> ScanProgressSink {
                Arc::new(move |percent| {
                    sink((f64::from(index) * 100.0 + percent) / f64::from(count));
                })
            });
            // One library's failed scan leaves the others' to run; a stop
            // ends the run.
            match self
                .run_scan(ScanRequest::defaults(ScanTrigger::Api, target), share)
                .await
            {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        failed.map_or(Ok(true), Err)
    }

    async fn stopped_scan_ended(&self) {
        // Subscribed before the check, so the scan's end between the check
        // and the wait is not missed.
        let mut changed = self.scan_progress.subscribe();
        loop {
            let stopping = lock_queue(&self.scan_queue)
                .running
                .as_ref()
                .is_some_and(|running| running.cancel.is_cancelled());
            // The worker signals after each scan's end, and when it goes away.
            if !stopping || changed.changed().await.is_err() {
                return;
            }
        }
    }

    fn is_scan_running(&self) -> bool {
        lock_queue(&self.scan_queue)
            .running
            .as_ref()
            .is_some_and(|running| running.validation)
    }

    async fn shutdown_scans(&self) {
        let mut progress = self.scan_progress.subscribe();
        {
            let mut queue = lock_queue(&self.scan_queue);
            queue.closed = true;
            let mut dropped: Vec<u64> = queue
                .pending
                .drain(..)
                .flat_map(|pending| pending.waiters.tickets)
                .collect();
            dropped.extend(
                queue
                    .lane
                    .drain(..)
                    .flat_map(|pending| pending.waiters.tickets),
            );
            for serving in queue.serving.values() {
                serving.cancel.cancel();
            }
            for ticket in dropped {
                queue.sinks.remove(&ticket);
                queue.finished.insert(ticket, ScanResult::Stopped);
            }
            if let Some(running) = &queue.running {
                running.cancel.cancel();
                tracing::info!("stopping the running library scan for shutdown");
            }
        }
        self.scan_progress.send_modify(|n| *n = n.wrapping_add(1));
        // The running scan stops before its next item (or out of a wait
        // before its current one writes anything), so this is bounded by
        // one item's writes.
        loop {
            if !lock_queue(&self.scan_queue).worker {
                break;
            }
            if progress.changed().await.is_err() {
                break;
            }
        }
        if let Some(tracker) = &self.scan_tracker {
            tracker.shutdown().await;
        }
    }
}

impl FerrofinLibraryManager {
    /// Queues `request` and returns the ticket its caller waits on (`None`
    /// when nobody waits, with no scanner attached, or once the host is
    /// shutting down), starting the queue's worker if none is running.
    fn submit(
        &self,
        request: ScanRequest,
        waiting: bool,
        progress: Option<ScanProgressSink>,
    ) -> Option<u64> {
        let Some(runner) = &self.scanner else {
            tracing::debug!(
                trigger = request.trigger.as_str(),
                "library scan queued (no scanner attached — no-op)"
            );
            return None;
        };
        let request_trigger = request.trigger;
        let trigger = request_trigger.as_str();
        let scope = scope_label(&request.scope);
        let (ticket, start, behind) = {
            let mut queue = lock_queue(&self.scan_queue);
            if queue.closed {
                tracing::debug!(trigger, scope, "library scan refused: shutting down");
                return None;
            }
            let behind = queue.running.is_some();
            let ticket = queue.enqueue(request, waiting);
            if let (Some(ticket), Some(progress)) = (ticket, progress) {
                queue.sinks.insert(ticket, progress);
            }
            let start = !queue.worker;
            queue.worker = true;
            (ticket, start, behind)
        };
        if behind {
            tracing::debug!(
                trigger,
                scope,
                "library scan already running; queued behind it"
            );
        }
        if start {
            self.start_worker(Arc::clone(runner), request_trigger);
        }
        ticket
    }

    /// Starts the queue's worker on a task of its own, inside a
    /// `library_scan` root span tagged with the trigger that started it — a
    /// scan is a background unit of work, never parented under the request
    /// span.
    fn start_worker(&self, runner: Arc<dyn ScanRunner>, trigger: ScanTrigger) {
        let worker = ScanWorker {
            runner,
            queue: Arc::clone(&self.scan_queue),
            progress: Arc::clone(&self.scan_progress),
            claims: self.claims.clone(),
        };
        let span = tracing::info_span!(parent: None, "library_scan", trigger = trigger.as_str());
        // Source Task.Run captures the culture of the caller that starts the
        // draining worker; subsequent enqueued requests share that worker.
        let task = tokio::spawn(ferrofin_util::current_culture::scope(
            ferrofin_util::current_culture::capture(),
            worker.drain().instrument(span),
        ));
        #[cfg(test)]
        {
            lock_queue(&self.scan_queue).worker_task = Some(task.abort_handle());
        }
        drop(task);
    }

    /// Queues the library scan for `request` and returns at once (Jellyfin's
    /// refresh is fire-and-forget — it must not block the HTTP handler).
    /// Shared by every queueing entry point.
    fn spawn_scan(&self, request: ScanRequest) {
        self.submit(request, false, None);
    }

    /// Queues the scan of `target` a library change ends with (upstream's
    /// `QueueLibraryScan`): a run of the "Scan Media Library" task once the
    /// composition root attached it, which starts now or, while the task
    /// runs, once that run ends; straight on the scan queue otherwise. A
    /// task that will not take it (the server is shutting down, or another
    /// run claimed it first, which scans the target anyway) leaves it to the
    /// scan queue.
    fn queue_library_change_scan(&self, target: ScanTarget) {
        if let Some(tasks) = self.refresh_task.get().and_then(std::sync::Weak::upgrade) {
            {
                let mut requested = lock_requested(&self.requested_scans);
                if !requested.contains(&target) {
                    requested.push(target.clone());
                }
            }
            match tasks.queue_library_change() {
                Ok(()) => return,
                Err(error) => {
                    tracing::debug!(%error, "the library change scans outside the Scan Media Library task");
                }
            }
        }
        self.spawn_scan(ScanRequest::defaults(ScanTrigger::Api, target));
    }

    /// Queues the scan for `request` and returns only once it has run,
    /// reporting its progress to `progress`.
    ///
    /// Used by the "Scan Media Library" scheduled task, whose upstream
    /// counterpart awaits the validation pass (`RefreshMediaLibraryTask
    /// .ExecuteAsync` → `await ValidateMediaLibraryInternal`), so "the task
    /// finished" means "the library is scanned", and a scan that failed or
    /// panicked fails the task.
    ///
    /// The scan runs on the queue's worker, never on this future.
    /// Cancelling this future — `POST /Library/Refresh`'s
    /// `CancelIfRunningAndQueue` cancelling the scheduled task, or the
    /// dashboard's stop button — withdraws only this caller's request: still
    /// queued, it is dropped unless a fire-and-forget request or another
    /// caller shares it; running, it stops cooperatively once nobody else
    /// wants it, with the item in progress written whole, not at all, or as
    /// far as it got and left unstamped for the next scan to redo. Only
    /// then does the next queued scan start, so a refresh's replacement task
    /// waits for the cancelled scan to end: at most one item — plus, when
    /// the scan is serving a priority-lane refresh at that moment, the
    /// rest of that refresh (it is not the cancelled caller's to stop).
    async fn run_scan(
        &self,
        request: ScanRequest,
        progress: Option<ScanProgressSink>,
    ) -> Result<bool, ServiceError> {
        // Subscribed before the request is queued, so no progress between
        // the check below and the wait is missed.
        let mut changed = self.scan_progress.subscribe();
        // A replacement worker (below) keeps the request's own trigger.
        let trigger = request.trigger;
        // Refused: scanning has shut down.
        let Some(ticket) = self.submit(request, true, progress) else {
            return Ok(false);
        };
        let _withdraw = QueuedTicket {
            queue: Arc::clone(&self.scan_queue),
            ticket,
        };
        loop {
            let (result, restart, lost) = {
                let mut queue = lock_queue(&self.scan_queue);
                let result = queue.finished.remove(&ticket);
                // A worker that went away before it drained the queue (its
                // task dropped) is replaced, so this request still runs —
                // only while the request is still queued: with no worker, a
                // request neither queued nor settled is gone, and starting
                // workers for it would only drain an empty queue over and
                // over.
                let orphaned = result.is_none() && !queue.worker && !queue.closed;
                let queued = queue.is_queued(ticket);
                let restart = orphaned && queued;
                queue.worker |= restart;
                (result, restart, orphaned && !queued)
            };
            match result {
                Some(ScanResult::Completed) => return Ok(true),
                Some(ScanResult::Stopped) => return Ok(false),
                Some(ScanResult::Failed(message)) => return Err(ServiceError::backend(message)),
                None if lost => {
                    return Err(ServiceError::backend(
                        "the scan request was lost before it ran".to_owned(),
                    ));
                }
                None => {}
            }
            if restart && let Some(runner) = &self.scanner {
                self.start_worker(Arc::clone(runner), trigger);
            }
            if changed.changed().await.is_err() {
                return Ok(false);
            }
        }
    }

    /// Whether no scan is running and none is queued.
    #[cfg(test)]
    fn scan_idle(&self) -> bool {
        let queue = lock_queue(&self.scan_queue);
        !queue.worker
            && queue.running.is_none()
            && queue.pending.is_empty()
            && queue.lane.is_empty()
            && queue.serving.is_empty()
    }
}

/// `BoxSet.Sort`'s `Enum.TryParse<ItemSortBy>(DisplayOrder)`: the name or the
/// number of an `ItemSortBy`, case-sensitively; a set that stored nothing
/// carries the constructor's `PremiereDate`, and anything unparseable sorts by it.
fn box_set_sort_by(stored: Option<&str>) -> ferrofin_model::live_tv::ItemSortBy {
    use ferrofin_model::json::enums::JsonEnum as _;
    use ferrofin_model::live_tv::ItemSortBy;
    let Some(text) = stored else {
        return ItemSortBy::PremiereDate;
    };
    let by_name = ItemSortBy::members()
        .iter()
        .find(|(name, _)| *name == text)
        .map(|(_, value)| *value);
    let by_number = text
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|value| ItemSortBy::members().iter().any(|(_, v)| v == value));
    by_name
        .or(by_number)
        .map_or(ItemSortBy::PremiereDate, ItemSortBy::from_json_value)
}

/// The `SortName` the C# getter reads on a save: from `ForcedSortName` when
/// one is set, else the per-kind `CreateSortName()`
/// ([`ferrofin_providers::metadata_merge::settle_sort_name`]).
///
/// A `LiveTvChannel` without a sort title keeps its stored key: its
/// `CreateSortName` starts with the channel number, which lives in the live TV
/// store and not on the row, and the guide refresh re-derives that key. So
/// clearing a channel's sort title keeps the key it gave until that refresh.
/// TODO(parity, open work item — NOT an accepted divergence): read the number
/// from `FerrofinLiveTvChannels` and key the row with the live TV crate's
/// `channel_sort_name`, so an edit re-keys a channel at once as upstream's does.
///
/// Unlike [`crate::kinds::saved_sort_name`], this applies the per-kind
/// `CreateSortName` overrides (episode, season, track numbers).
fn settle_saved_sort_name(item: &mut BaseItemEntity) {
    let forced = item
        .forced_sort_name
        .as_deref()
        .is_some_and(|f| !f.is_empty());
    if !forced
        && BaseItemKind::from_stored_type_name(&item.type_) == Some(BaseItemKind::LiveTvChannel)
    {
        return;
    }
    ferrofin_providers::metadata_merge::settle_sort_name(item);
}

mod item_refresh;

#[cfg(test)]
mod delete_tests;
#[cfg(test)]
mod item_refresh_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_count_service::FerrofinItemCountService;
    use crate::item_persistence_service::FerrofinItemPersistenceService;
    use crate::item_repository::FerrofinItemRepository;
    use crate::item_type_lookup::ItemTypeLookup;
    use crate::people_repository::FerrofinPeopleRepository;
    use crate::test_support::{
        seed_item, seed_item_genre, seed_named_item, set_clean_name, test_db,
    };
    use ferrofin_db::Database;
    use ferrofin_db::sql;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::ImageType;

    /// One run a [`GatedRunner`] made.
    #[derive(Debug, Clone, PartialEq)]
    struct Run {
        scope: ScanTarget,
        options: MetadataRefreshOptions,
        ancestors: MetadataRefreshOptions,
        /// Items it finished.
        items: usize,
        /// It stopped at an item boundary because it was cancelled.
        stopped: bool,
    }

    /// A scan stand-in of [`GatedRunner::ITEMS`] items: each item waits for a
    /// permit the test releases, and cancellation is checked between items
    /// (as the scanner does). Panics once told to, after its first permit.
    struct GatedRunner {
        runs: Mutex<Vec<Run>>,
        started: tokio::sync::watch::Sender<usize>,
        gate: tokio::sync::Semaphore,
        panic_next: std::sync::atomic::AtomicBool,
        fail_next: std::sync::atomic::AtomicBool,
        /// Serve the priority lane between two items, as the scanner does.
        serves_lane: std::sync::atomic::AtomicBool,
        /// The lane refreshes served inside a run: `(run index, target)`.
        served: Mutex<Vec<(usize, ScanTarget)>>,
        /// The next lane refresh taken panics the run serving it (before
        /// handing it back).
        panic_serving: std::sync::atomic::AtomicBool,
    }

    impl GatedRunner {
        const ITEMS: usize = 2;

        fn new() -> Arc<Self> {
            Arc::new(Self {
                runs: Mutex::new(Vec::new()),
                started: tokio::sync::watch::Sender::new(0),
                gate: tokio::sync::Semaphore::new(0),
                panic_next: std::sync::atomic::AtomicBool::new(false),
                fail_next: std::sync::atomic::AtomicBool::new(false),
                serves_lane: std::sync::atomic::AtomicBool::new(true),
                served: Mutex::new(Vec::new()),
                panic_serving: std::sync::atomic::AtomicBool::new(false),
            })
        }

        fn served(&self) -> Vec<(usize, ScanTarget)> {
            self.served.lock().expect("served").clone()
        }

        fn runs(&self) -> Vec<Run> {
            self.runs.lock().expect("runs").clone()
        }

        /// Waits until `n` runs have started.
        async fn started(&self, n: usize) {
            let mut started = self.started.subscribe();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                started.wait_for(|s| *s >= n),
            )
            .await
            .expect("the scan started in time")
            .expect("runner alive");
        }

        fn release(&self, n: usize) {
            self.gate.add_permits(n);
        }
    }

    #[async_trait]
    impl ScanRunner for GatedRunner {
        async fn run(
            &self,
            scope: &ScanTarget,
            run: ScanRun<'_>,
        ) -> Result<crate::library_scan::ScanOutcome, ServiceError> {
            let index = {
                let mut runs = self.runs.lock().expect("runs");
                runs.push(Run {
                    scope: scope.clone(),
                    options: run.options.clone(),
                    ancestors: run.ancestors.clone(),
                    items: 0,
                    stopped: false,
                });
                runs.len() - 1
            };
            self.started.send_modify(|s| *s += 1);
            for item in 1..=Self::ITEMS {
                // Between two items: the lane's refreshes run inline, a
                // folder's only inside a plain library validation.
                let folders = run.passes == ScanPasses::Library
                    && *run.options == MetadataRefreshOptions::default();
                if let Some(lane) = run
                    .lane
                    .filter(|_| self.serves_lane.load(std::sync::atomic::Ordering::SeqCst))
                {
                    while let Some(refresh) = lane
                        .next()
                        .or_else(|| folders.then(|| lane.next_folder(run.options)).flatten())
                    {
                        assert!(
                            !self
                                .panic_serving
                                .swap(false, std::sync::atomic::Ordering::SeqCst),
                            "a served refresh panicked"
                        );
                        self.served
                            .lock()
                            .expect("served")
                            .push((index, refresh.target.clone()));
                        lane.done(refresh, &Ok(crate::library_scan::ScanOutcome::default()));
                    }
                }
                if run.cancel.is_cancelled() {
                    self.runs.lock().expect("runs")[index].stopped = true;
                    return Ok(crate::library_scan::ScanOutcome {
                        stopped: true,
                        ..crate::library_scan::ScanOutcome::default()
                    });
                }
                self.gate.acquire().await.expect("gate open").forget();
                assert!(
                    !self
                        .panic_next
                        .swap(false, std::sync::atomic::Ordering::SeqCst),
                    "scan blew up"
                );
                self.runs.lock().expect("runs")[index].items += 1;
                if let Some(progress) = run.progress {
                    let percent = u32::try_from(item * 96 / Self::ITEMS).expect("percent");
                    progress(f64::from(percent));
                }
            }
            if self
                .fail_next
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(ServiceError::backend("disk full"));
            }
            Ok(crate::library_scan::ScanOutcome::default())
        }
    }

    /// Waits (bounded) until the manager holds no running and no queued scan.
    async fn until_idle(mgr: &FerrofinLibraryManager) {
        for _ in 0..500 {
            if mgr.scan_idle() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the scan queue never went idle");
    }

    /// Waits (bounded) until the queue holds `scans` scans with `tickets`
    /// waiting callers between them.
    async fn until_queued(mgr: &FerrofinLibraryManager, scans: usize, tickets: usize) {
        for _ in 0..500 {
            {
                let queue = lock_queue(&mgr.scan_queue);
                let waiting: usize = queue.pending.iter().map(|p| p.waiters.tickets.len()).sum();
                if queue.pending.len() == scans && waiting == tickets {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{scans} scans with {tickets} waiters never queued");
    }

    fn replace_all() -> MetadataRefreshOptions {
        MetadataRefreshOptions::for_item_refresh(
            ferrofin_traits::providers::MetadataRefreshMode::FullRefresh,
            ferrofin_traits::providers::MetadataRefreshMode::FullRefresh,
            true,
            false,
            false,
        )
    }

    fn none_none() -> MetadataRefreshOptions {
        MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::None,
            image_refresh_mode: MetadataRefreshMode::None,
            ..MetadataRefreshOptions::default()
        }
    }

    /// A finished run of `scope` with the default options.
    fn default_run(scope: ScanTarget) -> Run {
        Run {
            scope,
            options: MetadataRefreshOptions::default(),
            ancestors: MetadataRefreshOptions::default(),
            items: GatedRunner::ITEMS,
            stopped: false,
        }
    }

    fn spawn_scheduled(mgr: &FerrofinLibraryManager) -> tokio::task::JoinHandle<()> {
        let mgr = mgr.clone();
        tokio::spawn(async move {
            mgr.run_library_scan(ScanTrigger::Schedule, None)
                .await
                .expect("scan runs");
        })
    }

    #[tokio::test]
    async fn run_library_scan_returns_only_once_the_scan_has_finished() {
        // Upstream's "Scan Media Library" task awaits the validation pass
        // (`RefreshMediaLibraryTask.ExecuteAsync`:57-64), so the task is still
        // `Running` while the library is being written. This asserts both
        // halves of that: the caller returns once its scan ran and the queue
        // is idle, and a caller queued behind someone else's scan waits until
        // ITS OWN scan has run rather than returning immediately.
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        runner.release(GatedRunner::ITEMS);
        mgr.run_library_scan(ScanTrigger::Schedule, None)
            .await
            .expect("scan runs");
        until_idle(&mgr).await;
        assert_eq!(runner.runs(), vec![default_run(ScanTarget::All)]);

        // Queued path: a watcher scan runs; the scheduled run queues behind
        // it and returns only once its own scan ran.
        mgr.queue_library_scan().await.expect("queued");
        runner.started(2).await;
        let waiter = spawn_scheduled(&mgr);
        until_queued(&mgr, 1, 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !waiter.is_finished(),
            "a queued run must wait for its scan, not return at once"
        );
        runner.release(2 * GatedRunner::ITEMS);
        waiter.await.expect("joined");
        assert_eq!(runner.runs().len(), 3, "the queued run scanned");
        until_idle(&mgr).await;
    }

    /// A manager whose library changes scan through the "Scan Media
    /// Library" task of the registry it returns, as the composition root
    /// wires them.
    fn with_refresh_task(
        mgr: FerrofinLibraryManager,
    ) -> (Arc<FerrofinLibraryManager>, Arc<crate::FerrofinTaskManager>) {
        let mgr = Arc::new(mgr);
        let tasks = Arc::new(crate::FerrofinTaskManager::new());
        tasks.register(Arc::new(crate::RefreshLibraryTask::new(mgr.clone())));
        mgr.attach_refresh_task(&tasks);
        (mgr, tasks)
    }

    /// The "Scan Media Library" task as the dashboard reads it.
    fn refresh_task_info(tasks: &crate::FerrofinTaskManager) -> ferrofin_model::tasks::TaskInfo {
        tasks.get("RefreshLibrary").expect("the task is registered")
    }

    /// Waits (bounded) until the "Scan Media Library" task is idle with
    /// `runs` recorded runs behind it, and returns the last one's status.
    async fn until_task_ran(
        tasks: &crate::FerrofinTaskManager,
        runner: &GatedRunner,
        runs: usize,
    ) -> ferrofin_model::tasks::TaskCompletionStatus {
        for _ in 0..500 {
            let info = refresh_task_info(tasks);
            if info.state == ferrofin_model::tasks::TaskState::Idle
                && runner.runs().len() == runs
                && let Some(result) = info.last_execution_result
            {
                return result.status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the task never finished its {runs} runs");
    }

    /// gl-1598: a library change's scan is a run of the "Scan Media Library"
    /// task, as upstream's `QueueLibraryScan` queues `RefreshMediaLibraryTask`
    /// (v12.4 `LibraryManager.cs:3292-3295`), so the dashboard shows it
    /// running with its progress and records its result. A new library's
    /// scan keeps Ferrofin's scope: that library alone.
    #[tokio::test]
    async fn a_library_change_scans_as_the_refresh_library_task() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let (mgr, tasks) = with_refresh_task(manager(&db).with_scan_runner(runner.clone()));
        let library = Uuid::new_v4();

        mgr.queue_library_scan_scoped(library)
            .await
            .expect("queued");
        runner.started(1).await;
        let running = refresh_task_info(&tasks);
        assert_eq!(
            running.state,
            ferrofin_model::tasks::TaskState::Running,
            "the task runs the library's scan"
        );
        runner.release(GatedRunner::ITEMS);
        assert_eq!(
            until_task_ran(&tasks, &runner, 1).await,
            ferrofin_model::tasks::TaskCompletionStatus::Completed
        );
        assert_eq!(
            runner.runs(),
            vec![default_run(ScanTarget::Library(library))]
        );

        // The first collection's library, the seed's: every library.
        mgr.queue_library_scan().await.expect("queued");
        runner.release(GatedRunner::ITEMS);
        until_task_ran(&tasks, &runner, 2).await;
        assert_eq!(runner.runs()[1], default_run(ScanTarget::All));
        until_idle(&mgr).await;
    }

    /// A library change while the task runs waits for that run and then runs
    /// its own scan (upstream's `StartScanInBackground` drops it, a Jellyfin
    /// bug not ported). Changes queued behind one run share the next one.
    #[tokio::test]
    async fn library_changes_during_a_run_scan_after_it() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let (mgr, tasks) = with_refresh_task(manager(&db).with_scan_runner(runner.clone()));
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());

        tasks
            .queue("RefreshLibrary")
            .expect("the dashboard starts it");
        runner.started(1).await;
        mgr.queue_library_scan_scoped(first).await.expect("queued");
        mgr.queue_library_scan_scoped(second).await.expect("queued");
        mgr.queue_library_scan_scoped(first).await.expect("queued");
        runner.release(GatedRunner::ITEMS);
        runner.started(2).await;
        assert_eq!(
            refresh_task_info(&tasks).state,
            ferrofin_model::tasks::TaskState::Running,
            "the task runs the queued libraries' scans too"
        );
        runner.release(2 * GatedRunner::ITEMS);
        until_task_ran(&tasks, &runner, 3).await;
        assert_eq!(
            runner.runs(),
            vec![
                default_run(ScanTarget::All),
                default_run(ScanTarget::Library(first)),
                default_run(ScanTarget::Library(second)),
            ],
            "each library once, after the running scan"
        );
        until_idle(&mgr).await;
    }

    /// A library change's run scans each requested library in turn, each
    /// with an equal share of the run's progress, and every library alone
    /// when any change asked for that.
    #[tokio::test]
    async fn requested_scans_share_the_runs_progress() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink: ScanProgressSink = {
            let seen = Arc::clone(&seen);
            Arc::new(move |percent| seen.lock().expect("seen").push(percent))
        };

        lock_requested(&mgr.requested_scans)
            .extend([ScanTarget::Library(first), ScanTarget::Library(second)]);
        runner.release(2 * GatedRunner::ITEMS);
        assert!(
            mgr.run_requested_library_scans(Some(sink))
                .await
                .expect("scans run")
        );
        assert_eq!(*seen.lock().expect("seen"), vec![24.0, 48.0, 74.0, 98.0]);

        lock_requested(&mgr.requested_scans).extend([ScanTarget::Library(first), ScanTarget::All]);
        runner.release(GatedRunner::ITEMS);
        assert!(
            mgr.run_requested_library_scans(None)
                .await
                .expect("scan runs")
        );
        assert_eq!(
            runner.runs(),
            vec![
                default_run(ScanTarget::Library(first)),
                default_run(ScanTarget::Library(second)),
                default_run(ScanTarget::All),
            ]
        );
        until_idle(&mgr).await;
    }

    /// One library's failed scan leaves the other libraries the same run
    /// owes their scans, and the run records the failure.
    #[tokio::test]
    async fn a_failed_library_scan_leaves_the_others_to_run() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let (mgr, tasks) = with_refresh_task(manager(&db).with_scan_runner(runner.clone()));
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());

        tasks
            .queue("RefreshLibrary")
            .expect("the dashboard starts it");
        runner.started(1).await;
        mgr.queue_library_scan_scoped(first).await.expect("queued");
        mgr.queue_library_scan_scoped(second).await.expect("queued");
        runner.release(GatedRunner::ITEMS);
        runner.started(2).await;
        runner
            .fail_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runner.release(2 * GatedRunner::ITEMS);
        assert_eq!(
            until_task_ran(&tasks, &runner, 3).await,
            ferrofin_model::tasks::TaskCompletionStatus::Failed
        );
        assert_eq!(
            runner.runs()[2],
            default_run(ScanTarget::Library(second)),
            "the second library still scanned"
        );
        until_idle(&mgr).await;
    }

    /// A run another trigger asks for (`POST /Library/Refresh` replacing the
    /// running scan) scans every library even when a library change queued
    /// a run first: the two share one run, which keeps the full scan.
    #[tokio::test]
    async fn a_full_scan_queued_beside_a_library_change_stays_full() {
        use ferrofin_traits::tasks::TaskManager as _;

        let db = test_db().await;
        let runner = GatedRunner::new();
        let (mgr, tasks) = with_refresh_task(manager(&db).with_scan_runner(runner.clone()));
        let id = refresh_task_info(&tasks).id.expect("task id");

        tasks
            .queue("RefreshLibrary")
            .expect("the dashboard starts it");
        runner.started(1).await;
        mgr.queue_library_scan_scoped(Uuid::new_v4())
            .await
            .expect("queued");
        tasks
            .cancel_if_running_and_queue(&id)
            .await
            .expect("refresh replaces the running scan");
        runner.release(2 * GatedRunner::ITEMS);
        until_task_ran(&tasks, &runner, 2).await;
        let runs = runner.runs();
        assert!(runs[0].stopped, "the running scan stopped");
        assert_eq!(runs[1], default_run(ScanTarget::All), "{runs:?}");
        until_idle(&mgr).await;
    }

    /// `is_scan_running` is upstream's `IsScanRunning`: it holds for the whole
    /// of a full library validation and for nothing that never enters
    /// `ValidateMediaLibraryInternal` — one library's scan, the library
    /// monitor's changed paths, a refresh of every library over the API.
    #[tokio::test]
    async fn only_a_full_library_validation_reports_the_scan_running() {
        use crate::library_monitor::LibraryScanTrigger as _;

        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        assert!(!mgr.is_scan_running(), "nothing is running");

        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        assert!(
            mgr.is_scan_running(),
            "a full library validation is running"
        );
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert!(!mgr.is_scan_running(), "the validation finished");

        mgr.queue_library_scan_scoped(Uuid::new_v4())
            .await
            .expect("queued");
        runner.started(2).await;
        assert!(!mgr.is_scan_running(), "one library's scan");
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;

        mgr.queue_scan_paths(vec!["/m/a.mkv".to_owned()], ScanTrigger::Watcher)
            .await
            .expect("queued");
        runner.started(3).await;
        assert!(!mgr.is_scan_running(), "the library monitor's scan");
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;

        mgr.queue_refresh_scan(ScanTarget::All, &MetadataRefreshOptions::default())
            .await
            .expect("queued");
        runner.started(4).await;
        assert!(!mgr.is_scan_running(), "a refresh of every library");
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;
    }

    /// `POST /Library/Refresh` cancels the running scan task and starts a new
    /// one (`CancelIfRunningAndQueue`). Cancelling the task stops its scan
    /// between two items — the item in progress finishes — and releases the
    /// queue when the scan has really ended, so the next scan runs: nothing
    /// queues behind a scan that no longer exists (observed before this: two
    /// refreshes 0.5 s apart wedged scanning until restart).
    #[tokio::test]
    async fn cancelling_a_running_scan_stops_it_between_items_and_the_next_one_runs() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        let first = spawn_scheduled(&mgr);
        runner.started(1).await;
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        assert!(
            !mgr.scan_idle(),
            "the scan finishes the item in progress before it stops"
        );
        runner.release(1);
        until_idle(&mgr).await;
        assert_eq!(
            runner.runs(),
            vec![Run {
                items: 1,
                stopped: true,
                ..default_run(ScanTarget::All)
            }],
            "one item finished, then the scan stopped at the boundary"
        );

        runner.release(GatedRunner::ITEMS);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.run_library_scan(ScanTrigger::Schedule, None),
        )
        .await
        .expect("the next scan is not wedged")
        .expect("scan runs");
        assert_eq!(runner.runs()[1], default_run(ScanTarget::All));
        until_idle(&mgr).await;
    }

    /// The refresh race: the new scan task queues behind the one being
    /// cancelled before the cancellation lands. The cancelled scan stops at
    /// its next item boundary, and only then does the queued one run — not
    /// coalesced into nothing — and its caller returns once it has.
    #[tokio::test]
    async fn a_scan_queued_behind_a_cancelled_one_runs_after_it_stops() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        let first = spawn_scheduled(&mgr);
        runner.started(1).await;
        let second = spawn_scheduled(&mgr);
        until_queued(&mgr, 1, 1).await;
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        runner.release(1 + GatedRunner::ITEMS);
        tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the queued run returns")
            .expect("joined");
        assert_eq!(
            runner.runs(),
            vec![
                Run {
                    items: 1,
                    stopped: true,
                    ..default_run(ScanTarget::All)
                },
                default_run(ScanTarget::All),
            ]
        );
        until_idle(&mgr).await;
    }

    /// Two callers waiting on one queued scan: cancelling one of them while
    /// the scan runs does not stop it — the other still wants it.
    #[tokio::test]
    async fn cancelling_one_of_two_waiters_keeps_their_shared_scan_running() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let a = spawn_scheduled(&mgr);
        let b = spawn_scheduled(&mgr);
        until_queued(&mgr, 1, 2).await;
        runner.release(GatedRunner::ITEMS);
        runner.started(2).await;
        a.abort();
        assert!(a.await.expect_err("aborted").is_cancelled());
        runner.release(GatedRunner::ITEMS);
        tokio::time::timeout(std::time::Duration::from_secs(5), b)
            .await
            .expect("the other waiter returns")
            .expect("joined");
        assert_eq!(
            runner.runs(),
            vec![default_run(ScanTarget::All), default_run(ScanTarget::All)],
            "the shared scan ran to the end"
        );
        until_idle(&mgr).await;
    }

    /// A caller cancelled while its request is still queued withdraws it: a
    /// cancelled request does not run.
    #[tokio::test]
    async fn a_cancelled_waiter_withdraws_its_queued_request() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let waiter = spawn_scheduled(&mgr);
        until_queued(&mgr, 1, 1).await;
        waiter.abort();
        assert!(waiter.await.expect_err("aborted").is_cancelled());
        until_queued(&mgr, 0, 0).await;
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(runner.runs(), vec![default_run(ScanTarget::All)]);
    }

    /// Two callers queued behind a scan that is cancelled: it stops at its
    /// item boundary, then both queued scans run in order and both callers
    /// return.
    #[tokio::test]
    async fn two_callers_queued_behind_a_cancelled_scan_both_run_in_order() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let library = Uuid::from_u128(0xA);

        let first = spawn_scheduled(&mgr);
        runner.started(1).await;
        let replace = tokio::spawn({
            let mgr = mgr.clone();
            async move {
                mgr.run_scan(
                    ScanRequest::folder_refresh(ScanTarget::Library(library), replace_all()),
                    None,
                )
                .await
                .expect("scan runs");
            }
        });
        until_queued(&mgr, 1, 1).await;
        let full = spawn_scheduled(&mgr);
        until_queued(&mgr, 2, 2).await;
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        runner.release(1 + 2 * GatedRunner::ITEMS);
        for caller in [replace, full] {
            tokio::time::timeout(std::time::Duration::from_secs(5), caller)
                .await
                .expect("the caller returns")
                .expect("joined");
        }
        assert_eq!(
            runner.runs(),
            vec![
                Run {
                    items: 1,
                    stopped: true,
                    ..default_run(ScanTarget::All)
                },
                Run {
                    options: replace_all(),
                    ancestors: none_none(),
                    ..default_run(ScanTarget::Library(library))
                },
                default_run(ScanTarget::All),
            ]
        );
        until_idle(&mgr).await;
    }

    /// The Identify refresh (`run_refresh_scan`) goes into the priority lane:
    /// with a scan running, that scan serves it between two of its items, so
    /// the caller waits about one item — not for the scan — and the scan
    /// then goes on. Without a scanner it refuses rather than pretending.
    #[tokio::test]
    async fn an_identify_is_served_inside_the_running_scan() {
        let db = test_db().await;
        assert!(
            manager(&db)
                .run_refresh_scan(ScanTarget::All, &replace_all())
                .await
                .is_err(),
            "no scanner: refused"
        );
        let runner = GatedRunner::new();
        let mgr = Arc::new(manager(&db).with_scan_runner(runner.clone()));
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let item = ScanTarget::Items(vec!["/media/movies/Heat (1995)/Heat (1995).mkv".into()]);
        let waiting = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            let item = item.clone();
            async move { mgr.run_refresh_scan(item, &replace_all()).await }
        });
        // Not queued behind the running scan: waiting in the lane.
        for _ in 0..500 {
            if !lock_queue(&mgr.scan_queue).lane.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!waiting.is_finished());
        // The running scan finishes one item and serves the lane.
        runner.release(1);
        let ran = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("returned without waiting for the scan")
            .expect("task")
            .expect("refresh");
        assert!(ran);
        assert_eq!(runner.served(), vec![(0, item)]);
        let runs = runner.runs();
        assert_eq!(runs.len(), 1, "no scan of its own");
        assert_eq!(runs[0].items, 1, "the scan is still running");
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(runner.runs()[0].items, GatedRunner::ITEMS);
    }

    /// A scan that panics while it serves a lane refresh (past the scanner's
    /// own guard) cannot strand the refresh's waiter: the worker settles it
    /// as failed, the waiter gets the error, and no worker is started for a
    /// request that no longer exists (it used to restart workers over an
    /// empty queue in a hot loop).
    #[tokio::test]
    async fn a_refresh_lost_with_a_panicking_scan_fails_its_waiter() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = Arc::new(manager(&db).with_scan_runner(runner.clone()));
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let waiting = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move {
                mgr.run_refresh_scan(ScanTarget::Items(vec!["/m/a.mkv".into()]), &replace_all())
                    .await
            }
        });
        for _ in 0..500 {
            if !lock_queue(&mgr.scan_queue).lane.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        runner
            .panic_serving
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runner.release(1);
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the waiter was not stranded")
            .expect("task")
            .expect_err("its refresh was lost");
        assert!(
            err.to_string().contains("ended before it finished"),
            "{err}"
        );
        until_idle(&mgr).await;
        // No worker churn: nothing more runs, and the queue stays quiet.
        let progress = *mgr.scan_progress.borrow();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(*mgr.scan_progress.borrow(), progress, "no worker restarted");
        assert_eq!(runner.runs().len(), 1);
        // And the queue still works.
        runner.release(GatedRunner::ITEMS);
        mgr.run_refresh_scan(ScanTarget::Items(vec!["/m/b.mkv".into()]), &replace_all())
            .await
            .expect("the next refresh runs");
    }

    /// With no scan to serve it, an item's or a folder's refresh runs ahead
    /// of every queued scan (the lane first), and lane refreshes keep their
    /// order. A whole library's refresh is as large as a scan and queues like
    /// one.
    #[tokio::test]
    async fn item_and_folder_refreshes_run_ahead_of_queued_scans_in_order() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        runner
            .serves_lane
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let library = Uuid::from_u128(0xA);
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        mgr.queue_refresh_scan(ScanTarget::Library(library), &replace_all())
            .await
            .expect("library refresh");
        let first = ScanTarget::Items(vec!["/m/a.mkv".into()]);
        let folder = ScanTarget::Paths(vec!["/m/Show".into()]);
        let second = ScanTarget::Items(vec!["/m/b.mkv".into()]);
        for target in [&first, &folder, &second] {
            mgr.queue_refresh_scan(target.clone(), &replace_all())
                .await
                .expect("refresh");
        }
        runner.release(5 * GatedRunner::ITEMS);
        until_idle(&mgr).await;
        let scopes: Vec<ScanTarget> = runner.runs().into_iter().map(|r| r.scope).collect();
        assert_eq!(
            scopes,
            vec![
                ScanTarget::All,
                first,
                folder,
                second,
                ScanTarget::Library(library)
            ]
        );
    }

    /// A folder's refresh runs inside a plain library scan, which leaves the
    /// folder to it, but only when it does all the scan would do there: one
    /// that refreshes less waits for the scan to end, ahead of the queued
    /// ones.
    #[tokio::test]
    async fn a_plain_scan_serves_only_a_folder_refresh_that_covers_it() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        mgr.queue_library_scan().await.expect("queued");
        let covers = ScanTarget::Paths(vec!["/m/Show".into()]);
        let less = ScanTarget::Paths(vec!["/m/Other".into()]);
        for (target, options) in [
            (&less, none_none()),
            (&covers, MetadataRefreshOptions::default()),
        ] {
            mgr.queue_refresh_scan(target.clone(), &options)
                .await
                .expect("folder refresh");
        }
        runner.release(3 * GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(runner.served(), vec![(0, covers)]);
        let scopes: Vec<ScanTarget> = runner.runs().into_iter().map(|r| r.scope).collect();
        assert_eq!(scopes, vec![ScanTarget::All, less, ScanTarget::All]);
    }

    /// The scheduled refresh of a series does less than a library scan does
    /// there, so a running scan, whose listing of the series it would make
    /// out of date, does not serve it: it runs once the scan has ended. An
    /// Identify's folder, whose user waits, is served at once.
    #[tokio::test]
    async fn a_scan_serves_an_identified_folder_but_no_scheduled_series_refresh() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = Arc::new(manager(&db).with_scan_runner(runner.clone()));
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let scheduled = ScanTarget::Paths(vec!["/m/Show".into()]);
        let identified = ScanTarget::Paths(vec!["/m/Other".into()]);
        let mut waiting = Vec::new();
        for (target, options) in [
            (
                &scheduled,
                MetadataRefreshOptions {
                    image_refresh_mode: MetadataRefreshMode::ValidationOnly,
                    ..MetadataRefreshOptions::default()
                },
            ),
            (
                &identified,
                MetadataRefreshOptions {
                    search_result: Some(ferrofin_model::providers::RemoteSearchResult::default()),
                    ..replace_all()
                },
            ),
        ] {
            let (mgr, target) = (Arc::clone(&mgr), target.clone());
            waiting.push(tokio::spawn(async move {
                mgr.run_refresh_scan(target, &options).await
            }));
        }
        for _ in 0..500 {
            if lock_queue(&mgr.scan_queue).lane.len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        runner.release(2 * GatedRunner::ITEMS);
        until_idle(&mgr).await;
        for refresh in waiting {
            assert!(refresh.await.expect("task").expect("refresh"));
        }
        assert_eq!(runner.served(), vec![(0, identified)]);
        let scopes: Vec<ScanTarget> = runner.runs().into_iter().map(|r| r.scope).collect();
        assert_eq!(scopes, vec![ScanTarget::All, scheduled]);
    }

    /// A folder's refresh is never served inside another refresh, only item
    /// refreshes are: folders refresh one after another.
    #[tokio::test]
    async fn folder_refreshes_run_one_after_another() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let first = ScanTarget::Paths(vec!["/m/Show".into()]);
        let second = ScanTarget::Paths(vec!["/m/Other".into()]);
        let options = MetadataRefreshOptions::default();
        mgr.queue_refresh_scan(first.clone(), &options)
            .await
            .expect("folder refresh");
        runner.started(1).await;
        mgr.queue_refresh_scan(second.clone(), &options)
            .await
            .expect("folder refresh");
        runner.release(2 * GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(runner.served(), []);
        let scopes: Vec<ScanTarget> = runner.runs().into_iter().map(|r| r.scope).collect();
        assert_eq!(scopes, vec![first, second]);
    }

    /// An artist's refresh, known only by name or with its albums' folders
    /// to validate, is served by a running scan at its next item boundary, so
    /// its music pass never runs beside the scan's.
    #[tokio::test]
    async fn an_artist_refresh_rides_the_lane() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let by_name = ScanTarget::Artist {
            id: Uuid::from_u128(0xA1),
            path: None,
            folders: Vec::new(),
        };
        let with_folders = ScanTarget::Artist {
            id: Uuid::from_u128(0xA2),
            path: None,
            folders: vec!["/music/Artist".to_owned()],
        };
        for target in [&by_name, &with_folders] {
            mgr.queue_refresh_scan(target.clone(), &replace_all())
                .await
                .expect("artist refresh");
        }
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(
            runner.served(),
            vec![(0, by_name), (0, with_folders)],
            "served inside the scan"
        );
        assert_eq!(runner.runs().len(), 1);
    }

    /// A running scan serves every waiting lane refresh at its next item
    /// boundary, in the order they were queued.
    #[tokio::test]
    async fn a_running_scan_serves_the_lane_in_order() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        let targets: Vec<ScanTarget> = ["/m/a.mkv", "/m/b.mkv", "/m/c.mkv"]
            .iter()
            .map(|p| ScanTarget::Items(vec![(*p).to_owned()]))
            .collect();
        for target in &targets {
            mgr.queue_refresh_scan(target.clone(), &replace_all())
                .await
                .expect("item refresh");
        }
        runner.release(GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(
            runner.served(),
            targets.into_iter().map(|t| (0, t)).collect::<Vec<_>>()
        );
        assert_eq!(runner.runs().len(), 1);
    }

    /// A scan that panics must not wedge scanning either: it is contained in
    /// its own task, and what was queued behind it still runs.
    #[tokio::test]
    async fn a_panicking_scan_does_not_wedge_the_next_one() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let library = Uuid::from_u128(0xA);

        // Fire-and-forget scan that panics once released.
        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        // A folder refresh queued behind it.
        mgr.queue_refresh_scan(ScanTarget::Library(library), &replace_all())
            .await
            .expect("queued");
        until_queued(&mgr, 1, 0).await;
        runner
            .panic_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runner.release(1 + GatedRunner::ITEMS);
        until_idle(&mgr).await;
        let runs = runner.runs();
        assert_eq!(runs.len(), 2, "the queued refresh ran after the panic");
        assert_eq!(
            runs[1],
            Run {
                options: replace_all(),
                ancestors: none_none(),
                ..default_run(ScanTarget::Library(library))
            }
        );

        runner.release(GatedRunner::ITEMS);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.run_library_scan(ScanTrigger::Schedule, None),
        )
        .await
        .expect("not wedged")
        .expect("scan runs");
        assert_eq!(runner.runs().len(), 3);
    }

    /// "Replace all metadata" on library A queued with a default full scan
    /// behind a running scan: both run, in order, and the replace applies to
    /// A only — the default scan neither swallows it nor is widened by it.
    #[tokio::test]
    async fn a_replace_on_one_library_and_a_default_full_scan_both_run() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let library = Uuid::from_u128(0xA);

        mgr.queue_library_scan().await.expect("queued");
        runner.started(1).await;
        mgr.queue_refresh_scan(ScanTarget::Library(library), &replace_all())
            .await
            .expect("queued");
        until_queued(&mgr, 1, 0).await;
        mgr.queue_library_scan().await.expect("queued");
        until_queued(&mgr, 2, 0).await;
        runner.release(3 * GatedRunner::ITEMS);
        until_idle(&mgr).await;
        assert_eq!(
            runner.runs(),
            vec![
                default_run(ScanTarget::All),
                Run {
                    options: replace_all(),
                    ancestors: none_none(),
                    ..default_run(ScanTarget::Library(library))
                },
                default_run(ScanTarget::All),
            ]
        );
    }

    /// The scheduled task fails when its scan failed or panicked (upstream
    /// records the exception as a `Failed` run), and gets the scan's
    /// progress while it runs.
    #[tokio::test]
    async fn the_waiting_run_gets_its_scans_progress_and_failure() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink: ScanProgressSink = {
            let seen = Arc::clone(&seen);
            Arc::new(move |percent| seen.lock().expect("seen").push(percent))
        };
        runner.release(GatedRunner::ITEMS);
        assert!(
            mgr.run_library_scan(ScanTrigger::Schedule, Some(sink))
                .await
                .expect("scan runs")
        );
        assert_eq!(*seen.lock().expect("seen"), vec![48.0, 96.0]);

        runner
            .fail_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runner.release(GatedRunner::ITEMS);
        let err = mgr
            .run_library_scan(ScanTrigger::Schedule, None)
            .await
            .expect_err("failed");
        assert!(err.to_string().contains("disk full"), "{err}");

        runner
            .panic_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runner.release(GatedRunner::ITEMS);
        let err = mgr
            .run_library_scan(ScanTrigger::Schedule, None)
            .await
            .expect_err("panicked");
        assert!(err.to_string().contains("panicked"), "{err}");

        runner.release(GatedRunner::ITEMS);
        mgr.run_library_scan(ScanTrigger::Schedule, None)
            .await
            .expect("scanning goes on");
        until_idle(&mgr).await;
    }

    /// The dashboard's "Scan Media Library": the task's progress moves with
    /// the scan (`GET /ScheduledTasks` shows it while it runs), and a scan
    /// that failed records the run as `Failed`, not `Completed`.
    #[tokio::test]
    async fn the_scan_media_library_task_shows_progress_and_fails_with_its_scan() {
        use crate::scheduled_tasks::{FerrofinTaskManager, RefreshLibraryTask};
        use ferrofin_model::tasks::{TaskCompletionStatus, TaskState};
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let tasks = FerrofinTaskManager::new();
        tasks.register(Arc::new(RefreshLibraryTask::new(Arc::new(mgr))));
        let info = |tasks: &FerrofinTaskManager| tasks.get("RefreshLibrary").expect("task");
        let until_idle = |tasks: FerrofinTaskManager| async move {
            for _ in 0..500 {
                if info(&tasks).state == TaskState::Idle {
                    return info(&tasks);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the task never finished");
        };

        tasks.queue("RefreshLibrary").expect("queued");
        runner.started(1).await;
        // The run reports 0 before the scan reports anything
        // (`RefreshMediaLibraryTask`'s `progress.Report(0)`): 0 %, not none.
        assert_eq!(info(&tasks).current_progress_percentage, Some(0.0));
        runner.release(1);
        for _ in 0..500 {
            if info(&tasks).current_progress_percentage == Some(48.0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let running = info(&tasks);
        assert_eq!(running.state, TaskState::Running);
        assert_eq!(running.current_progress_percentage, Some(48.0));
        runner.release(1);
        let done = until_idle(tasks.clone()).await;
        assert_eq!(
            done.last_execution_result.expect("result").status,
            TaskCompletionStatus::Completed
        );

        runner
            .fail_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        tasks.queue("RefreshLibrary").expect("queued");
        runner.release(GatedRunner::ITEMS);
        let failed = until_idle(tasks.clone()).await;
        let result = failed.last_execution_result.expect("result");
        assert_eq!(result.status, TaskCompletionStatus::Failed);
        assert!(
            result
                .error_message
                .is_some_and(|m| m.contains("disk full")),
            "the scan's error is the run's"
        );
    }

    /// A scan the host's shutdown stops — or refuses, once it has shut
    /// down — ends the "Scan Media Library" run as `Cancelled`, not
    /// `Completed` (upstream's `OperationCanceledException` out of
    /// `ExecuteAsync`).
    #[tokio::test]
    async fn the_scan_media_library_task_is_cancelled_when_shutdown_stops_its_scan() {
        use crate::scheduled_tasks::{FerrofinTaskManager, RefreshLibraryTask};
        use ferrofin_model::tasks::{TaskCompletionStatus, TaskState};
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let tasks = FerrofinTaskManager::new();
        tasks.register(Arc::new(RefreshLibraryTask::new(Arc::new(mgr.clone()))));
        let status = |tasks: FerrofinTaskManager| async move {
            for _ in 0..500 {
                let info = tasks.get("RefreshLibrary").expect("task");
                if info.state == TaskState::Idle {
                    return info.last_execution_result.expect("result").status;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the task never finished");
        };

        tasks.queue("RefreshLibrary").expect("queued");
        runner.started(1).await;
        let shutdown = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.shutdown_scans().await }
        });
        // The running scan is cancelled under the same lock that closes the
        // queue; then its item in progress may finish.
        while !lock_queue(&mgr.scan_queue).closed {
            tokio::task::yield_now().await;
        }
        runner.release(1);
        shutdown.await.expect("joined");
        assert_eq!(
            status(tasks.clone()).await,
            TaskCompletionStatus::Cancelled,
            "a stopped scan cancels the run"
        );

        tasks.queue("RefreshLibrary").expect("queued");
        assert_eq!(
            status(tasks.clone()).await,
            TaskCompletionStatus::Cancelled,
            "a refused scan cancels the run"
        );
        assert_eq!(runner.runs().len(), 1, "nothing ran after shutdown");
    }

    /// `POST /Library/Refresh` over a running "Scan Media Library"
    /// (`CancelIfRunningAndQueue`): the stop reaches the run's scan wait, so
    /// the scan it leaves stops at its next item; the run stays Cancelling
    /// until then and records Cancelled, well inside the stop's drop wait;
    /// and the queued run, with its own scan, starts only after that.
    #[tokio::test]
    async fn a_refresh_over_a_running_scan_task_cancels_it_and_scans_after_it() {
        use crate::scheduled_tasks::{FerrofinTaskManager, RefreshLibraryTask};
        use ferrofin_model::tasks::{TaskCompletionStatus, TaskState};
        use ferrofin_traits::tasks::TaskManager as _;
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let tasks = FerrofinTaskManager::new();
        tasks.register(Arc::new(RefreshLibraryTask::new(Arc::new(mgr.clone()))));
        let id = ferrofin_traits::tasks::task_id_for_key("RefreshLibrary");

        tasks.queue("RefreshLibrary").expect("queued");
        runner.started(1).await;
        tasks
            .cancel_if_running_and_queue(&id)
            .await
            .expect("refresh");
        assert_eq!(runner.runs().len(), 1, "no scan beside the stopping one");
        // The left scan finishes its item in progress, then stops, and the
        // first run records Cancelled; the queued one runs after it.
        let stopped = std::time::Instant::now();
        runner.release(1);
        for _ in 0..500 {
            let info = tasks.get("RefreshLibrary").expect("task");
            if info.state == TaskState::Running
                && info
                    .last_execution_result
                    .is_some_and(|r| r.status == TaskCompletionStatus::Cancelled)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            stopped.elapsed() < crate::scheduled_tasks::STOP_WAIT,
            "the stop reached the scan wait, not the drop"
        );
        runner.started(2).await;
        runner.release(GatedRunner::ITEMS);
        for _ in 0..500 {
            if tasks.get("RefreshLibrary").expect("task").state == TaskState::Idle {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let done = tasks.get("RefreshLibrary").expect("task");
        assert_eq!(done.state, TaskState::Idle);
        assert_eq!(
            done.last_execution_result.expect("result").status,
            TaskCompletionStatus::Completed
        );
        let runs = runner.runs();
        assert!(runs[0].stopped, "the left scan stopped at its next item");
        assert_eq!(runs[1].items, GatedRunner::ITEMS);
    }

    /// A "Scan Media Library" run over a gated scan, stopped from the
    /// dashboard while the scan is on its first item, with the scan's
    /// manager and runner.
    async fn stopped_scan_task() -> (
        crate::scheduled_tasks::FerrofinTaskManager,
        FerrofinLibraryManager,
        Arc<GatedRunner>,
    ) {
        use crate::scheduled_tasks::{FerrofinTaskManager, RefreshLibraryTask};
        use ferrofin_model::tasks::TaskState;
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let tasks = FerrofinTaskManager::new();
        tasks.register(Arc::new(RefreshLibraryTask::new(Arc::new(mgr.clone()))));
        tasks.queue("RefreshLibrary").expect("queued");
        runner.started(1).await;
        tasks.cancel("RefreshLibrary").expect("stop");
        // Long enough for a run that does not wait for its scan to end.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            tasks.get("RefreshLibrary").expect("task").state,
            TaskState::Cancelling,
            "the run waits for its scan, which is still on its item"
        );
        (tasks, mgr, runner)
    }

    /// The dashboard's Stop on a running "Scan Media Library": the run stays
    /// `Cancelling` while its scan finishes the item in progress, and records
    /// Cancelled only once the scan has ended, as upstream's does when
    /// `ValidateMediaLibraryInternal` returns.
    #[tokio::test]
    async fn a_stopped_scan_task_stays_cancelling_until_its_scan_ends() {
        use ferrofin_model::tasks::{TaskCompletionStatus, TaskState};
        let (tasks, mgr, runner) = stopped_scan_task().await;
        assert!(!runner.runs()[0].stopped, "the scan has not ended");

        runner.release(1);
        for _ in 0..500 {
            if tasks.get("RefreshLibrary").expect("task").state == TaskState::Idle {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let done = tasks.get("RefreshLibrary").expect("task");
        assert_eq!(done.state, TaskState::Idle);
        assert_eq!(
            done.last_execution_result.expect("result").status,
            TaskCompletionStatus::Cancelled
        );
        assert!(runner.runs()[0].stopped, "the scan ended before the run");
        until_idle(&mgr).await;
    }

    /// The host shutting down while a stopped run waits for its scan, whose
    /// item never ends: the registry's shutdown is not held by the scan. The
    /// run is dropped when its stop wait ends, inside the shutdown's own
    /// wait, and scanning shuts down once the item does end.
    #[tokio::test]
    async fn shutdown_is_not_held_by_a_stopped_scan_tasks_wait() {
        use ferrofin_model::tasks::{TaskCompletionStatus, TaskState};
        let (tasks, mgr, runner) = stopped_scan_task().await;

        // No database work from here on, so the clock can be the test's.
        tokio::time::pause();
        let began = tokio::time::Instant::now();
        tasks.shutdown().await;
        assert!(
            began.elapsed() <= crate::scheduled_tasks::STOP_WAIT,
            "the shutdown waited {:?}",
            began.elapsed()
        );
        tokio::time::resume();
        let done = tasks.get("RefreshLibrary").expect("task");
        assert_eq!(done.state, TaskState::Idle);
        assert_eq!(
            done.last_execution_result.expect("result").status,
            TaskCompletionStatus::Cancelled
        );

        // The scan still on its item ends once that item does.
        runner.release(1);
        tokio::time::timeout(std::time::Duration::from_secs(5), mgr.shutdown_scans())
            .await
            .expect("scanning shut down");
        assert!(runner.runs()[0].stopped);
    }

    /// A run stopped while another caller's scan runs has nothing to wait
    /// for: only a scan that was told to stop is waited on.
    #[tokio::test]
    async fn stopped_scan_ended_does_not_wait_for_a_scan_nobody_stopped() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let scan = spawn_scheduled(&mgr);
        runner.started(1).await;

        tokio::time::timeout(std::time::Duration::from_secs(5), mgr.stopped_scan_ended())
            .await
            .expect("no wait for a scan that goes on");
        assert_eq!(runner.runs()[0].items, 0, "the scan is still on its item");

        runner.release(GatedRunner::ITEMS);
        scan.await.expect("joined");
        until_idle(&mgr).await;
    }

    /// The host's teardown: the running scan stops at its next item
    /// boundary and is awaited, the queued ones are dropped (their callers
    /// return), and nothing is queued any more.
    #[tokio::test]
    async fn shutdown_stops_the_running_scan_and_refuses_new_ones() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        let first = spawn_scheduled(&mgr);
        runner.started(1).await;
        mgr.queue_refresh_scan(ScanTarget::Library(Uuid::from_u128(0xA)), &replace_all())
            .await
            .expect("queued");
        let queued = spawn_scheduled(&mgr);
        until_queued(&mgr, 2, 1).await;

        let shutdown = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.shutdown_scans().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !shutdown.is_finished(),
            "shutdown waits for the item in progress"
        );
        runner.release(1);
        tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
            .await
            .expect("shutdown returns")
            .expect("joined");
        assert!(mgr.scan_idle());
        for caller in [first, queued] {
            tokio::time::timeout(std::time::Duration::from_secs(5), caller)
                .await
                .expect("the caller returns")
                .expect("joined");
        }
        assert_eq!(
            runner.runs(),
            vec![Run {
                items: 1,
                stopped: true,
                ..default_run(ScanTarget::All)
            }],
            "the running scan stopped at its boundary; the queued ones never ran"
        );

        mgr.queue_library_scan().await.expect("refused quietly");
        assert!(
            !mgr.run_library_scan(ScanTrigger::Schedule, None)
                .await
                .expect("refused quietly"),
            "a refused scan did not run to its end"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(runner.runs().len(), 1, "nothing runs after shutdown");
        assert!(mgr.scan_idle());
    }

    /// A worker whose task dies (the runtime dropping it, or a panic in the
    /// worker itself) aborts the scan it was running — it cannot overlap the
    /// next one — and hands the request back to its waiter, which starts a
    /// new worker.
    #[tokio::test]
    async fn a_worker_that_dies_hands_its_scan_back_to_the_waiter() {
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());

        let waiter = spawn_scheduled(&mgr);
        runner.started(1).await;
        lock_queue(&mgr.scan_queue)
            .worker_task
            .take()
            .expect("a worker")
            .abort();
        // The waiter restarts the request on a new worker.
        runner.started(2).await;
        runner.release(GatedRunner::ITEMS);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the waiter returns")
            .expect("joined");
        let runs = runner.runs();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].items, 0, "the aborted scan did no more work");
        assert_eq!(runs[1], default_run(ScanTarget::All));
        until_idle(&mgr).await;
    }

    fn request(scope: ScanTarget, options: MetadataRefreshOptions) -> ScanRequest {
        ScanRequest {
            scope,
            options,
            ancestors: MetadataRefreshOptions::default(),
            trigger: ScanTrigger::Api,
            passes: ScanPasses::Library,
            priority: false,
            folder: false,
            aggregate: false,
        }
    }

    fn scopes(queue: &ScanQueue) -> Vec<(ScanTarget, bool)> {
        queue
            .pending
            .iter()
            .map(|p| {
                (
                    p.request.scope.clone(),
                    p.request.options == MetadataRefreshOptions::default(),
                )
            })
            .collect()
    }

    fn paths(list: &[&str]) -> ScanTarget {
        ScanTarget::Paths(list.iter().map(|p| (*p).to_owned()).collect())
    }

    #[test]
    fn queued_path_scans_union_only_when_they_refresh_alike() {
        let mut queue = ScanQueue::default();
        let a = queue.enqueue(
            request(paths(&["/m/a"]), MetadataRefreshOptions::default()),
            true,
        );
        let b = queue.enqueue(
            request(paths(&["/m/b", "/m/a"]), MetadataRefreshOptions::default()),
            true,
        );
        queue.enqueue(
            request(paths(&["/m/d"]), MetadataRefreshOptions::default()),
            false,
        );
        let c = queue.enqueue(request(paths(&["/m/c"]), replace_all()), true);
        // A folder refresh's path scan (its ancestors take `None`/`None`)
        // does not join the watcher's, even with equal options.
        queue.enqueue(
            ScanRequest::folder_refresh(paths(&["/m/e"]), MetadataRefreshOptions::default()),
            false,
        );
        assert_eq!(
            scopes(&queue),
            vec![
                (paths(&["/m/a", "/m/b", "/m/d"]), true),
                (paths(&["/m/c"]), false),
                (paths(&["/m/e"]), true),
            ]
        );
        assert_eq!(
            queue.pending[0].waiters.tickets,
            vec![a.unwrap(), b.unwrap()]
        );
        assert_eq!(queue.pending[0].waiters.detached, 1);
        assert_eq!(queue.pending[1].waiters.tickets, vec![c.unwrap()]);
    }

    #[test]
    fn a_queued_full_scan_covers_library_and_path_scans_that_refresh_alike() {
        let mut queue = ScanQueue::default();
        let lib = ScanTarget::Library(Uuid::from_u128(1));
        let replace = queue.enqueue(request(lib.clone(), replace_all()), true);
        let p = queue.enqueue(
            request(paths(&["/m/a"]), MetadataRefreshOptions::default()),
            true,
        );
        let l = queue.enqueue(
            request(lib.clone(), MetadataRefreshOptions::default()),
            false,
        );
        assert_eq!(l, None, "a fire-and-forget request gets no ticket");
        let full = queue.enqueue(
            request(ScanTarget::All, MetadataRefreshOptions::default()),
            true,
        );
        // The full scan takes the earliest covered scan's place and their
        // waiters; the replace (other options) is untouched.
        assert_eq!(
            scopes(&queue),
            vec![(lib.clone(), false), (ScanTarget::All, true)]
        );
        assert_eq!(queue.pending[0].waiters.tickets, vec![replace.unwrap()]);
        assert_eq!(
            queue.pending[1].waiters.tickets,
            vec![full.unwrap(), p.unwrap()]
        );
        assert_eq!(queue.pending[1].waiters.detached, 1);
        // Later library/path scans that refresh alike join it.
        let late_p = queue.enqueue(
            request(paths(&["/m/z"]), MetadataRefreshOptions::default()),
            true,
        );
        let late_l = queue.enqueue(request(lib, MetadataRefreshOptions::default()), true);
        assert_eq!(queue.pending.len(), 2);
        assert_eq!(
            queue.pending[1].waiters.tickets,
            vec![full.unwrap(), p.unwrap(), late_p.unwrap(), late_l.unwrap()]
        );
        // A second full scan of the same options joins too.
        queue.enqueue(
            request(ScanTarget::All, MetadataRefreshOptions::default()),
            false,
        );
        assert_eq!(queue.pending.len(), 2);
    }

    /// gl-595: the `AggregateFolder`'s refresh does more than the user
    /// root's (its own image, its `PlaylistsFolder`'s playlists), so it takes
    /// a queued user-root refresh's place, or takes a later one in, while a
    /// queued user-root refresh or library validation never takes it in.
    #[test]
    fn only_an_aggregate_refresh_covers_an_aggregate_refresh() {
        let aggregate = || ScanRequest {
            aggregate: true,
            ..ScanRequest::folder_refresh(ScanTarget::All, MetadataRefreshOptions::default())
        };
        let user_root =
            || ScanRequest::folder_refresh(ScanTarget::All, MetadataRefreshOptions::default());
        for (first, second) in [(user_root(), aggregate()), (aggregate(), user_root())] {
            let mut queue = ScanQueue::default();
            queue.enqueue(first, true);
            queue.enqueue(second, true);
            assert_eq!(queue.pending.len(), 1);
            assert!(
                queue.pending[0].request.aggregate,
                "the aggregate refresh runs"
            );
            assert_eq!(queue.pending[0].waiters.tickets.len(), 2);
        }
        let mut queue = ScanQueue::default();
        queue.enqueue(
            request(ScanTarget::All, MetadataRefreshOptions::default()),
            false,
        );
        queue.enqueue(aggregate(), false);
        assert_eq!(
            queue.pending.len(),
            2,
            "library validation covers no aggregate refresh"
        );
    }

    #[test]
    fn a_queued_full_scan_does_not_swallow_other_options() {
        let mut queue = ScanQueue::default();
        queue.enqueue(
            request(ScanTarget::All, MetadataRefreshOptions::default()),
            false,
        );
        let lib = ScanTarget::Library(Uuid::from_u128(1));
        queue.enqueue(request(lib.clone(), replace_all()), false);
        queue.enqueue(request(paths(&["/m/a"]), replace_all()), false);
        assert_eq!(
            scopes(&queue),
            vec![
                (ScanTarget::All, true),
                (lib, false),
                (paths(&["/m/a"]), false)
            ]
        );
    }

    #[test]
    fn a_library_scan_never_becomes_a_full_scan() {
        let mut queue = ScanQueue::default();
        let a = ScanTarget::Library(Uuid::from_u128(1));
        let b = ScanTarget::Library(Uuid::from_u128(2));
        queue.enqueue(request(a.clone(), MetadataRefreshOptions::default()), false);
        queue.enqueue(
            request(paths(&["/m/x"]), MetadataRefreshOptions::default()),
            false,
        );
        queue.enqueue(request(b.clone(), MetadataRefreshOptions::default()), false);
        // The same library again joins its queued scan.
        queue.enqueue(request(a.clone(), MetadataRefreshOptions::default()), false);
        assert_eq!(
            scopes(&queue),
            vec![(a, true), (paths(&["/m/x"]), true), (b, true)]
        );
        assert_eq!(queue.pending[0].waiters.detached, 2);
        assert!(
            queue
                .pending
                .iter()
                .all(|p| p.request.scope != ScanTarget::All)
        );
    }

    fn changed(list: &[&str]) -> ScanTarget {
        ScanTarget::Changed(list.iter().map(|p| (*p).to_owned()).collect())
    }

    /// The library monitor's request (the watcher, the *arr webhooks):
    /// `ChangedExternally`'s default refresh of what the paths belong to,
    /// nothing for the folders above it, and only the touched items'
    /// closing passes — never a full scan.
    #[test]
    fn a_watcher_report_is_a_changed_path_scan_of_the_default_options() {
        let request = ScanRequest::changed(vec!["/m/a.mkv".to_owned()], ScanTrigger::Watcher);
        assert_eq!(request.scope, changed(&["/m/a.mkv"]));
        assert_eq!(request.options, MetadataRefreshOptions::default());
        assert_eq!(request.ancestors, none_none());
        assert_eq!(request.passes, ScanPasses::Touched);
        assert_eq!(request.trigger, ScanTrigger::Watcher);
        assert!(!request.priority);
    }

    /// A watcher report never escalates: beside a queued library scan it
    /// queues on its own (no full scan appears), reports union among
    /// themselves only, and a folder refresh's path scan never joins them.
    #[test]
    fn changed_path_scans_union_and_never_turn_a_library_scan_into_a_full_one() {
        let mut queue = ScanQueue::default();
        let lib = ScanTarget::Library(Uuid::from_u128(1));
        queue.enqueue(
            request(lib.clone(), MetadataRefreshOptions::default()),
            false,
        );
        queue.enqueue(
            ScanRequest::changed(vec!["/m/a".to_owned()], ScanTrigger::Watcher),
            false,
        );
        queue.enqueue(
            ScanRequest::folder_refresh(paths(&["/m/f"]), MetadataRefreshOptions::default()),
            false,
        );
        queue.enqueue(
            ScanRequest::changed(
                vec!["/m/b".to_owned(), "/m/a".to_owned()],
                ScanTrigger::Watcher,
            ),
            false,
        );
        // A library scan arriving after the report does not swallow it either.
        let other = ScanTarget::Library(Uuid::from_u128(2));
        queue.enqueue(
            request(other.clone(), MetadataRefreshOptions::default()),
            false,
        );
        assert_eq!(
            scopes(&queue),
            vec![
                (lib, true),
                (changed(&["/m/a", "/m/b"]), true),
                (paths(&["/m/f"]), true),
                (other, true),
            ]
        );
        assert_eq!(queue.pending[1].waiters.detached, 2);
        assert!(
            queue
                .pending
                .iter()
                .all(|p| p.request.scope != ScanTarget::All),
            "no request escalated into a full scan"
        );
    }

    /// A webhook batch joins a queued watcher batch like any two reports
    /// (the trigger never changes what runs); the joined scan keeps the
    /// queued request's trigger.
    #[test]
    fn webhook_and_watcher_batches_join_under_the_queued_trigger() {
        let mut queue = ScanQueue::default();
        queue.enqueue(
            ScanRequest::changed(vec!["/m/a".to_owned()], ScanTrigger::Watcher),
            false,
        );
        queue.enqueue(
            ScanRequest::changed(vec!["/m/b".to_owned()], ScanTrigger::Webhook),
            false,
        );
        queue.enqueue(
            ScanRequest::changed(vec!["/m/c".to_owned()], ScanTrigger::Watcher),
            false,
        );
        queue.enqueue(
            ScanRequest::changed(vec!["/m/d".to_owned()], ScanTrigger::Webhook),
            false,
        );
        let queued: Vec<(ScanTarget, ScanTrigger)> = queue
            .pending
            .iter()
            .map(|p| (p.request.scope.clone(), p.request.trigger))
            .collect();
        assert_eq!(
            queued,
            vec![(
                changed(&["/m/a", "/m/b", "/m/c", "/m/d"]),
                ScanTrigger::Watcher
            )]
        );
    }

    /// A report that arrives while a full scan is still queued joins it (the
    /// full scan will see the file); a full scan queued after reports takes
    /// them over. A full scan of other options covers neither.
    #[test]
    fn a_queued_full_scan_covers_changed_path_scans() {
        let mut queue = ScanQueue::default();
        queue.enqueue(
            ScanRequest::changed(vec!["/m/a".to_owned()], ScanTrigger::Watcher),
            false,
        );
        queue.enqueue(request(ScanTarget::All, replace_all()), false);
        let full = queue.enqueue(
            request(ScanTarget::All, MetadataRefreshOptions::default()),
            true,
        );
        assert_eq!(
            scopes(&queue),
            vec![(ScanTarget::All, true), (ScanTarget::All, false)],
            "the default full scan took the report's place"
        );
        let late = queue.enqueue(
            ScanRequest::changed(vec!["/m/z".to_owned()], ScanTrigger::Watcher),
            false,
        );
        assert_eq!(late, None);
        assert_eq!(
            queue.pending.len(),
            2,
            "the late report joined the full scan"
        );
        assert_eq!(queue.pending[0].waiters.tickets, vec![full.unwrap()]);
        assert_eq!(queue.pending[0].waiters.detached, 2);
    }

    #[test]
    fn a_withdrawn_request_leaves_the_queue_unless_someone_else_wants_it() {
        let mut queue = ScanQueue::default();
        let lib = ScanTarget::Library(Uuid::from_u128(1));
        let alone = queue
            .enqueue(request(lib, MetadataRefreshOptions::default()), true)
            .unwrap();
        let shared_a = queue
            .enqueue(
                request(paths(&["/m/a"]), MetadataRefreshOptions::default()),
                true,
            )
            .unwrap();
        let shared_b = queue
            .enqueue(
                request(paths(&["/m/b"]), MetadataRefreshOptions::default()),
                true,
            )
            .unwrap();
        let detached = queue.enqueue(request(ScanTarget::All, replace_all()), false);
        assert_eq!(detached, None);
        let joined = queue
            .enqueue(request(ScanTarget::All, replace_all()), true)
            .unwrap();
        queue.withdraw(alone);
        queue.withdraw(shared_a);
        queue.withdraw(joined);
        assert_eq!(
            scopes(&queue),
            vec![(paths(&["/m/a", "/m/b"]), true), (ScanTarget::All, false)],
            "the path scan still has a waiter; the full scan a detached request"
        );
        assert_eq!(queue.pending[0].waiters.tickets, vec![shared_b]);
        // A finished ticket is collected by the withdrawal too: no leak.
        queue.finished.insert(shared_b, ScanResult::Completed);
        queue.withdraw(shared_b);
        assert!(queue.finished.is_empty());
    }

    /// Withdrawing from the RUNNING scan stops it only when nobody else —
    /// no other caller, no fire-and-forget request — wants it.
    #[test]
    fn a_running_scan_is_cancelled_only_when_its_last_waiter_withdraws() {
        let running = |tickets: Vec<u64>, detached| ScanQueue {
            worker: true,
            running: Some(RunningScan {
                waiters: Waiters { tickets, detached },
                cancel: ScanCancel::new(),
                validation: true,
            }),
            ..ScanQueue::default()
        };
        let cancelled = |queue: &ScanQueue| {
            queue
                .running
                .as_ref()
                .is_some_and(|r| r.cancel.is_cancelled())
        };

        let mut queue = running(vec![1, 2], 0);
        queue.withdraw(1);
        assert!(!cancelled(&queue), "caller 2 still waits");
        queue.withdraw(2);
        assert!(cancelled(&queue));

        let mut queue = running(vec![1], 1);
        queue.withdraw(1);
        assert!(
            !cancelled(&queue),
            "a fire-and-forget request still wants it"
        );

        let mut queue = running(vec![1], 0);
        queue.withdraw(7);
        assert!(!cancelled(&queue), "an unrelated ticket changes nothing");
    }

    #[tokio::test]
    async fn queue_library_scan_scoped_walks_only_that_library() {
        use crate::file_system::FerrofinFileSystem;
        use crate::library_scan::LibraryScanner;
        use crate::virtual_folder_manager::FerrofinVirtualFolderManager;
        use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
        use ferrofin_model::entities::CollectionTypeOptions;
        use ferrofin_traits::library::VirtualFolderManager;

        let tmp = tempfile::tempdir().unwrap();
        let movies = tmp.path().join("movies");
        let tv = tmp.path().join("tv");
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::write(movies.join("The Matrix (1999).mkv"), b"").unwrap();
        std::fs::create_dir_all(tv.join("Firefly/Season 01")).unwrap();
        std::fs::write(tv.join("Firefly/Season 01/Firefly S01E01.mkv"), b"").unwrap();

        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("default"))
                .with_item_store(persistence.clone()),
        );
        for (name, ct, media) in [
            ("Movies", CollectionTypeOptions::movies, &movies),
            ("TV", CollectionTypeOptions::tvshows, &tv),
        ] {
            vf.add_virtual_folder(
                name,
                Some(ct),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: media.to_string_lossy().into_owned(),
                    }],
                    ..LibraryOptions::default()
                },
            )
            .await
            .unwrap();
        }
        let tv_cf = vf
            .get_virtual_folders()
            .await
            .unwrap()
            .iter()
            .find(|f| f.name.as_deref() == Some("TV"))
            .and_then(|f| f.item_id.as_deref())
            .map(|s| Uuid::parse_str(s).unwrap())
            .unwrap();
        let scanner = Arc::new(LibraryScanner::new(
            vf,
            Arc::new(FerrofinFileSystem::new()),
            persistence,
        ));
        let mgr = manager(&db).with_scanner(scanner);

        mgr.queue_library_scan_scoped(tv_cf).await.expect("queued");
        // The scan runs on a spawned task; poll (through the manager's own query
        // API, not raw SQL — the SQL-boundary ratchet) until it lands the episode.
        let count = |kind| {
            let mgr = &mgr;
            async move {
                mgr.query_items(&InternalItemsQuery {
                    include_item_types: vec![kind],
                    ..Default::default()
                })
                .await
                .expect("query")
                .items
                .len()
            }
        };
        for _ in 0..200 {
            if count(BaseItemKind::Episode).await == 1 && mgr.scan_idle() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            count(BaseItemKind::Episode).await,
            1,
            "the scoped TV library was scanned"
        );
        assert_eq!(
            count(BaseItemKind::Movie).await,
            0,
            "the movie library must not be scanned"
        );
    }

    /// `LibraryScanTrigger::queue_scan_paths` has no full-scan default any
    /// more; the manager's queues the reported paths as a changed-path scan.
    /// A report that arrives while a full scan RUNS is not folded into it
    /// (the scan may be past its files): it queues and runs, scoped, after.
    #[tokio::test]
    async fn a_report_during_a_running_full_scan_runs_after_it_scoped() {
        use crate::library_monitor::LibraryScanTrigger;
        let db = test_db().await;
        let runner = GatedRunner::new();
        let mgr = manager(&db).with_scan_runner(runner.clone());
        let waiter = spawn_scheduled(&mgr);
        runner.started(1).await;
        mgr.queue_scan_paths(
            vec!["/media/tv/Show/Season 1/e.mkv".to_owned()],
            ScanTrigger::Watcher,
        )
        .await
        .expect("queued");
        until_queued(&mgr, 1, 0).await;
        runner.release(2 * GatedRunner::ITEMS);
        waiter.await.expect("joined");
        until_idle(&mgr).await;
        assert_eq!(
            runner.runs(),
            vec![
                default_run(ScanTarget::All),
                Run {
                    ancestors: none_none(),
                    ..default_run(changed(&["/media/tv/Show/Season 1/e.mkv"]))
                },
            ]
        );
    }

    #[tokio::test]
    async fn queue_scan_paths_ingests_only_the_changed_paths() {
        use crate::file_system::FerrofinFileSystem;
        use crate::library_monitor::LibraryScanTrigger;
        use crate::library_scan::LibraryScanner;
        use crate::virtual_folder_manager::FerrofinVirtualFolderManager;
        use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
        use ferrofin_model::entities::CollectionTypeOptions;
        use ferrofin_traits::library::VirtualFolderManager;

        let tmp = tempfile::tempdir().unwrap();
        let movies = tmp.path().join("movies");
        let tv = tmp.path().join("tv");
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::write(movies.join("The Matrix (1999).mkv"), b"").unwrap();
        std::fs::create_dir_all(tv.join("Firefly/Season 01")).unwrap();
        let episode = tv.join("Firefly/Season 01/Firefly S01E01.mkv");
        std::fs::write(&episode, b"").unwrap();

        let db = test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let vf: Arc<dyn VirtualFolderManager> = Arc::new(
            FerrofinVirtualFolderManager::new(tmp.path().join("default"))
                .with_item_store(persistence.clone()),
        );
        for (name, ct, media) in [
            ("Movies", CollectionTypeOptions::movies, &movies),
            ("TV", CollectionTypeOptions::tvshows, &tv),
        ] {
            vf.add_virtual_folder(
                name,
                Some(ct),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: media.to_string_lossy().into_owned(),
                    }],
                    ..LibraryOptions::default()
                },
            )
            .await
            .unwrap();
        }
        let scanner = Arc::new(LibraryScanner::new(
            vf,
            Arc::new(FerrofinFileSystem::new()),
            persistence,
        ));
        let mgr = manager(&db).with_scanner(scanner);

        // Report the episode's path (what the monitor dispatches after a settle
        // window): its hierarchy lands, the movie library is never planned.
        mgr.queue_scan_paths(
            vec![episode.to_string_lossy().into_owned()],
            ScanTrigger::Webhook,
        )
        .await
        .expect("queued");
        let count = |kind| {
            let mgr = &mgr;
            async move {
                mgr.query_items(&InternalItemsQuery {
                    include_item_types: vec![kind],
                    ..Default::default()
                })
                .await
                .expect("query")
                .items
                .len()
            }
        };
        for _ in 0..200 {
            if count(BaseItemKind::Episode).await == 1 && mgr.scan_idle() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(count(BaseItemKind::Episode).await, 1, "the episode landed");
        assert_eq!(count(BaseItemKind::Series).await, 1, "with its series");
        assert_eq!(
            count(BaseItemKind::Movie).await,
            0,
            "the untouched movie library must not be scanned"
        );
    }

    /// gl-1590: a chapter image whose row carries no date is served dated
    /// `MinValue`, as upstream reads it (`GetValueOrDefault()`), not "now".
    #[tokio::test]
    async fn a_chapter_image_without_a_date_is_dated_min_value() {
        use ferrofin_traits::persistence::ChapterRepository as _;
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let chapters = Arc::new(crate::chapter_repository::FerrofinChapterRepository::new(
            db.clone(),
        ));
        chapters
            .save_chapters(
                item,
                &[ferrofin_db::entities::base_items::ChapterEntity {
                    item_id: item.to_string(),
                    chapter_index: 0,
                    start_position_ticks: 0,
                    name: None,
                    image_path: Some("/meta/chapters/0.jpg".to_owned()),
                    image_date_modified: None,
                }],
            )
            .await
            .expect("save");
        let mgr = manager(&db).with_chapters(chapters);
        let image = mgr
            .get_chapter_image(item, 0)
            .await
            .expect("image")
            .expect("present");
        assert_eq!(
            image.date_modified,
            ferrofin_model::json::datetime::dotnet_min()
        );
    }

    struct ScanPodGuard(Option<std::process::Child>);

    impl ScanPodGuard {
        fn kill_and_wait(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for ScanPodGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

    const HA06_POD_MODE: &str = "FERROFIN_HA_POD";

    async fn ha06_pod_db() -> Database {
        let mut settings = ferrofin_db::postgres::PostgresSettings {
            host: std::env::var("FERROFIN_HA_HOST").expect("pod host"),
            port: Some(
                std::env::var("FERROFIN_HA_PORT")
                    .expect("pod port")
                    .parse()
                    .expect("port"),
            ),
            user: std::env::var("FERROFIN_HA_USER").expect("pod user"),
            name: std::env::var("FERROFIN_HA_DB").expect("pod database"),
            password: None,
            ssl_mode: None,
            ssl_root_cert: None,
        };
        let password = std::env::var("FERROFIN_HA_PASS").unwrap_or_default();
        if !password.is_empty() {
            settings.password = Some(ferrofin_model::secret::Secret::new(password));
        }
        Database::connect_postgres(&settings, Some(2), Some(128))
            .await
            .expect("pod database")
    }

    /// `HA-06`: the production worker claims an arbitrary pending shared row
    /// (no matching local request), holds it until a real process is SIGKILLed,
    /// and after expiry the surviving pod's worker resets and re-claims it
    /// (`Attempt = 2`, fence + 1) and finishes it.
    #[allow(clippy::too_many_lines)] // real child process, crash, takeover by worker
    #[tokio::test]
    async fn ha_06_scan_is_claimed_once_and_reclaimed_after_a_crash() {
        use ferrofin_db::cluster_scan_requests;
        use ferrofin_db::cluster_sessions;
        use ferrofin_db::test_support::postgres::TestServer;

        if std::env::var(HA06_POD_MODE).is_ok() {
            let db = ha06_pod_db().await;
            let runner = GatedRunner::new();
            let worker = Arc::new(crate::ha_claims::ClaimWorker::with_owner(
                db.clone(),
                "ha-06-a",
            ));
            let mgr = manager(&db)
                .with_scan_runner(runner)
                .with_claim_worker(worker);
            let _ = mgr.run_library_scan(ScanTrigger::Api, None).await;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;

        // The crashed work is a library scan seeded as a shared row; neither
        // pod has a matching local request for it.
        let crashed_library = Uuid::new_v4();
        let crashed_request =
            ScanRequest::defaults(ScanTrigger::Api, ScanTarget::Library(crashed_library));
        let (key, kind, target_id) = crashed_request.claim_row();
        let payload = serde_json::to_string(&crashed_request).expect("payload");
        let seed = crate::ha_claims::ClaimWorker::with_owner(db_a.clone(), "ha-06-seed");
        let row_id = seed
            .enqueue_scan_payload(
                &key,
                &kind,
                target_id.as_deref(),
                1,
                Some("test"),
                Some(&payload),
            )
            .await
            .expect("enqueue")
            .expect("new row");

        let module = module_path!();
        let test_name = format!(
            "{}::ha_06_scan_is_claimed_once_and_reclaimed_after_a_crash",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        );
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--exact")
            .arg(test_name)
            .arg("--nocapture")
            .env(HA06_POD_MODE, "hold")
            .env("FERROFIN_HA_HOST", &test.settings.host)
            .env(
                "FERROFIN_HA_PORT",
                test.settings.port.unwrap_or(5432).to_string(),
            )
            .env("FERROFIN_HA_USER", &test.settings.user)
            .env("FERROFIN_HA_DB", &test.settings.name)
            .env(
                "FERROFIN_HA_PASS",
                test.settings
                    .password
                    .as_ref()
                    .map_or("", ferrofin_model::secret::Secret::expose),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn pod A");
        let mut pod = ScanPodGuard(Some(child));

        // Pod A's production worker claims the arbitrary pending row.
        let mut conn = db_a.writer().acquire().await.expect("acquire");
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let row = cluster_scan_requests::by_id(&mut conn, row_id)
                    .await
                    .expect("by id")
                    .expect("row");
                if row.status == "running" && row.claimed_by.as_deref() == Some("ha-06-a") {
                    assert_eq!(row.attempt, 1);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("pod A claimed the shared scan");
        drop(conn);

        // SIGKILL the worker, inject expiry on the database clock.
        pod.kill_and_wait();
        {
            let mut conn = db_a.writer().acquire().await.expect("acquire");
            let now = cluster_sessions::database_now_ms(&mut conn)
                .await
                .expect("clock");
            sql::query(r#"UPDATE "FerrofinScanRequests" SET "ExpiresAtMs" = ?1 WHERE "Id" = ?2"#)
                .bind(now - 1)
                .bind(row_id)
                .execute(&mut conn)
                .await
                .expect("expire");
        }

        // The survivor's production worker starts on an unrelated local scan,
        // recovers the crashed shared row first, and runs it.
        let runner = GatedRunner::new();
        let mgr = manager(&db_b)
            .with_scan_runner(runner.clone())
            .with_claim_worker(Arc::new(crate::ha_claims::ClaimWorker::with_owner(
                db_b.clone(),
                "ha-06-b",
            )));
        let scan = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.run_library_scan(ScanTrigger::Api, None).await }
        });
        runner.started(1).await;
        let first_run = runner.runs().remove(0);
        assert_eq!(
            first_run.scope,
            ScanTarget::Library(crashed_library),
            "the survivor runs the crashed row without a matching local request"
        );
        runner.release(GatedRunner::ITEMS);
        runner.started(2).await;
        assert_eq!(
            runner.runs().last().expect("second run").scope,
            ScanTarget::All
        );
        runner.release(GatedRunner::ITEMS);
        let completed = tokio::time::timeout(std::time::Duration::from_secs(10), scan)
            .await
            .expect("the local scan finishes")
            .expect("task")
            .expect("scan");
        assert!(completed);
        until_idle(&mgr).await;
        let mut conn = db_a.writer().acquire().await.expect("acquire");
        let row = cluster_scan_requests::by_id(&mut conn, row_id)
            .await
            .expect("by id")
            .expect("row");
        assert_eq!(row.status, "completed");
        assert_eq!(row.attempt, 2, "the crash re-claim is attempt 2");
        assert_eq!(row.fencing_token, 2, "the fence grew");
        assert_eq!(row.claimed_by.as_deref(), Some("ha-06-b"));
    }

    /// `HA-06` at the manager: of two pods queuing the same library scan, one
    /// claims the shared row and walks the library; the other coalesces onto
    /// it, leaves the walk to the owner and reports its request done.
    #[allow(clippy::too_many_lines)] // two pods on one database, gated scan
    #[tokio::test]
    async fn two_pods_run_one_shared_scan() {
        use ferrofin_db::test_support::postgres::TestServer;

        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;
        let runner_a = GatedRunner::new();
        let runner_b = GatedRunner::new();
        let worker = |db: &Database, owner: &str| {
            Arc::new(crate::ha_claims::ClaimWorker::with_owner(db.clone(), owner))
        };
        let mgr_a = manager(&db_a)
            .with_scan_runner(runner_a.clone())
            .with_claim_worker(worker(&db_a, "pod-a"));
        let mgr_b = manager(&db_b)
            .with_scan_runner(runner_b.clone())
            .with_claim_worker(worker(&db_b, "pod-b"));

        // Pod A queues the scan and holds it mid-walk.
        let scan_a = tokio::spawn({
            let mgr = mgr_a.clone();
            async move { mgr.run_library_scan(ScanTrigger::Api, None).await }
        });
        runner_a.started(1).await;

        // Pod B queues the same scan: it coalesces onto A's running row and
        // waits for A to finish it, without walking the library itself.
        let mut scan_b = tokio::spawn({
            let mgr = mgr_b.clone();
            async move { mgr.run_library_scan(ScanTrigger::Api, None).await }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut scan_b)
                .await
                .is_err(),
            "pod B waits for the shared scan's outcome instead of reporting early"
        );
        assert!(
            runner_b.runs().is_empty(),
            "pod B never walks the library: {:?}",
            runner_b.runs()
        );

        runner_a.release(GatedRunner::ITEMS);
        let a = scan_a.await.expect("task").expect("scan");
        assert!(a);
        let b = tokio::time::timeout(std::time::Duration::from_secs(10), scan_b)
            .await
            .expect("pod B returns once pod A finishes")
            .expect("task");
        assert!(b.expect("scan"), "pod B sees the shared scan completed");
        assert_eq!(runner_a.runs().len(), 1, "pod A walked it once");
        assert!(
            runner_b.runs().is_empty(),
            "pod B never walked it: {:?}",
            runner_b.runs()
        );
        until_idle(&mgr_a).await;
        until_idle(&mgr_b).await;
    }

    /// Builds a manager backed by real repositories over the given database.
    fn manager(db: &Database) -> FerrofinLibraryManager {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        FerrofinLibraryManager::new(
            Arc::new(FerrofinItemRepository::new(db.clone(), lookup.clone())),
            Arc::new(FerrofinItemCountService::new(db.clone())),
            Arc::new(FerrofinItemPersistenceService::new(db.clone())),
            Arc::new(FerrofinPeopleRepository::new(db.clone())),
        )
    }

    #[tokio::test]
    async fn extra_series_owners_honor_live_library_grouping_options() {
        use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
        use ferrofin_traits::library::VirtualFolderManager;
        let tmp = tempfile::tempdir().unwrap();
        let db = test_db().await;
        let vf = Arc::new(crate::FerrofinVirtualFolderManager::new(
            tmp.path().join("views"),
        ));
        vf.add_virtual_folder(
            "TV",
            Some(ferrofin_model::entities::CollectionTypeOptions::tvshows),
            &LibraryOptions {
                path_infos: vec![MediaPathInfo {
                    path: tmp.path().to_string_lossy().into_owned(),
                }],
                enable_automatic_series_grouping: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut items = Vec::new();
        for name in ["A", "B"] {
            items.push(BaseItemEntity {
                id: guid_to_db(Uuid::new_v4()),
                type_: "MediaBrowser.Controller.Entities.TV.Series".into(),
                path: Some(tmp.path().join(name).to_string_lossy().into_owned()),
                name: Some(name.into()),
                presentation_unique_key: Some("same-series".into()),
                ..Default::default()
            });
        }
        let store = FerrofinItemPersistenceService::new(db.clone());
        store.save_items(&items).await.unwrap();
        let mgr = manager(&db).with_virtual_folders(vf.clone());
        let id = Uuid::parse_str(&items[0].id).unwrap();
        let got = mgr.get_extra_owner_ids_batch(&items).await.unwrap();
        assert_eq!(got[&id], vec![id]);
        let folder = vf.get_virtual_folders().await.unwrap().remove(0);
        let mut options = folder.library_options.unwrap();
        options.enable_automatic_series_grouping = true;
        vf.update_library_options("TV", &options).await.unwrap();
        assert_eq!(
            mgr.get_extra_owner_ids_batch(&items).await.unwrap()[&id].len(),
            2
        );
    }

    /// `GET /MusicGenres/{name}` (and its `/Genres`, `/Studios`, `/Artists`
    /// siblings) is `CreateItemByName<T>` upstream: the row is MATERIALIZED by
    /// the lookup, which is why Jellyfin answers 200 for a name the library does
    /// not carry and Ferrofin used to answer 404.
    #[tokio::test]
    async fn a_by_name_lookup_materializes_the_item_the_way_create_item_by_name_does() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = test_db().await;
        let meta = tmp.path().join("metadata");
        let store = crate::by_name_store::ByNameStore::new(
            Arc::new(FerrofinItemPersistenceService::new(db.clone())),
            meta.join("Genre"),
            meta.join("MusicGenre"),
            meta.join("Studio"),
            meta.join("artists"),
        );
        let mgr = manager(&db).with_by_name_store(store);

        for (kind, dir) in [
            (BaseItemKind::MusicGenre, "MusicGenre"),
            (BaseItemKind::Genre, "Genre"),
            (BaseItemKind::Studio, "Studio"),
            (BaseItemKind::MusicArtist, "artists"),
        ] {
            let row = mgr
                .get_named_item(kind, "Zzznope")
                .await
                .expect("lookup")
                .unwrap_or_else(|| panic!("{kind:?} materialized"));
            assert_eq!(row.name.as_deref(), Some("Zzznope"));
            assert_eq!(
                row.path.as_deref(),
                Some(meta.join(dir).join("Zzznope").to_string_lossy().as_ref()),
                "{kind:?} carries its metadata path"
            );
        }

        // Person is NOT a `CreateItemByName` kind — `GetPerson` is a plain
        // query, and Jellyfin 404s an unknown person. Materializing one here
        // would invent an item Jellyfin does not have.
        assert!(
            mgr.get_named_item(BaseItemKind::Person, "Zzznope")
                .await
                .expect("lookup")
                .is_none()
        );
    }

    /// The id-only resolution is the per-credit hot path (every credited name on
    /// every DTO page). C# splits it the same way — `GetItemByNameId` derives,
    /// only `CreateItemByName` writes — so this must stay read-only.
    #[tokio::test]
    async fn the_by_name_id_lookup_never_writes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = test_db().await;
        let meta = tmp.path().join("metadata");
        let mgr = manager(&db).with_by_name_store(crate::by_name_store::ByNameStore::new(
            Arc::new(FerrofinItemPersistenceService::new(db.clone())),
            meta.join("Genre"),
            meta.join("MusicGenre"),
            meta.join("Studio"),
            meta.join("artists"),
        ));

        let ids = mgr
            .get_named_item_ids(BaseItemKind::Genre, &["Zzznope".to_owned()])
            .await
            .expect("ids");
        assert_eq!(ids, vec![None], "an unknown name resolves to nothing");
        assert!(
            mgr.get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Genre],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("list")
            .is_empty(),
            "no row was written on the id path"
        );
    }

    /// v12.2 `UpdateItemsAsync` runs `OnMetadataChanged` on each item before
    /// it is saved (`ParentalRatingScoreTests`): a saved item stores its
    /// score, a custom rating wins over the official one, and clearing the
    /// ratings clears the score.
    #[tokio::test]
    async fn saved_items_store_the_score_of_their_ratings() {
        let db = test_db().await;
        let data = tempfile::tempdir().unwrap();
        let base = manager(&db);
        let localization = Arc::new(crate::LocalizationManager::new("US"));
        let score = |rating| {
            localization
                .get_rating_score(rating, None)
                .map(|score| i64::from(score.score))
        };
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            localization.clone(),
            data.path().to_string_lossy().into_owned(),
        ));
        let mgr = base.with_visibility(visibility);
        let id = Uuid::from_u128(0x7a01);
        let stored = || async { mgr.get_item_by_id(id).await.expect("read").expect("row") };

        let movie = BaseItemEntity {
            id: guid_to_db(id),
            type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .expect("movie")
                .to_owned(),
            name: Some("Up".to_owned()),
            official_rating: Some("G".to_owned()),
            custom_rating: Some("NC-17".to_owned()),
            ..BaseItemEntity::default()
        };
        mgr.update_items(&[movie], None).await.expect("first save");
        assert_eq!(
            stored().await.inherited_parental_rating_value,
            score("NC-17")
        );
        assert_ne!(score("NC-17"), score("G"));

        let mut row = stored().await;
        row.custom_rating = None;
        mgr.update_items(&[row], None).await.expect("official");
        assert_eq!(stored().await.inherited_parental_rating_value, score("G"));

        let mut row = stored().await;
        row.custom_rating = Some("NC-17".to_owned());
        mgr.update_items(&[row], None).await.expect("custom");
        assert_eq!(
            stored().await.inherited_parental_rating_value,
            score("NC-17")
        );

        let mut row = stored().await;
        row.custom_rating = None;
        row.official_rating = None;
        mgr.update_items(&[row], None).await.expect("cleared");
        assert_eq!(stored().await.inherited_parental_rating_value, None);
    }

    /// Each metadata edit made while a scan runs is handed to that scan once,
    /// for it to read the item again before it saves it, and stays known as
    /// an edit since every earlier mark, for the walk's check before a save;
    /// while none runs nothing is kept, as the next scan reads every row
    /// afresh.
    #[tokio::test]
    async fn an_edit_is_handed_to_the_running_scan_once() {
        let db = test_db().await;
        let mgr = manager(&db);
        let movie = Uuid::from_u128(0x91);
        seed_named_item(&db, movie, BaseItemKind::Movie, "Solaris").await;
        let lane = QueueLane {
            queue: Arc::clone(&mgr.scan_queue),
            progress: Arc::clone(&mgr.scan_progress),
        };
        mgr.update_item_locked_fields(movie, &[0])
            .await
            .expect("idle edit");
        assert!(lane.edited().is_empty(), "no scan runs: nothing kept");
        assert!(!lane.edited_since(movie, 0), "no scan runs: nothing kept");

        lock_queue(&mgr.scan_queue).running = Some(RunningScan {
            waiters: Waiters::default(),
            cancel: ScanCancel::new(),
            validation: true,
        });
        let before = lane.edit_mark();
        let row = mgr.get_item_by_id(movie).await.expect("read").expect("row");
        mgr.update_items(std::slice::from_ref(&row), None)
            .await
            .expect("row");
        mgr.update_people(&row, &[]).await.expect("people");
        mgr.update_item_provider_ids(movie, &[("Tmdb".to_owned(), "603".to_owned())])
            .await
            .expect("provider ids");
        mgr.update_item_locked_fields(movie, &[0])
            .await
            .expect("locked fields");
        mgr.update_item_rating(row).await.expect("rating");
        assert_eq!(lane.edited(), [movie; 5]);
        assert!(lane.edited().is_empty(), "handed over once");
        assert!(
            lane.edited_since(movie, before),
            "taking the edits leaves the walk's check its answer"
        );
        assert!(
            !lane.edited_since(Uuid::from_u128(0x92), before),
            "another item"
        );
        let after = lane.edit_mark();
        assert!(!lane.edited_since(movie, after), "no edit since");

        mgr.update_item_locked_fields(movie, &[1])
            .await
            .expect("late edit");
        assert!(lane.edited_since(movie, after), "edited since");
        lock_queue(&mgr.scan_queue).finish_running(&ScanResult::Completed);
        assert!(
            lane.edited().is_empty(),
            "the next scan reads every row afresh"
        );
        assert!(
            !lane.edited_since(movie, before),
            "the next scan reads every row afresh"
        );
    }

    #[tokio::test]
    async fn update_items_reindexes_the_filter_facets() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x77);
        seed_named_item(&db, id, BaseItemKind::Movie, "Solaris").await;
        let mgr = manager(&db);

        // A metadata edit sets genres/tags on the row; the filter facets read
        // `ItemValues`, so the update must re-index them without a rescan.
        let mut row = mgr.get_item_by_id(id).await.expect("read").expect("row");
        row.genres = Some("Sci-Fi".to_owned());
        row.tags = Some("4K|Christmas".to_owned());
        mgr.update_items(&[row], None).await.expect("update");

        let facets = mgr
            .get_query_filters_legacy(&InternalItemsQuery::default())
            .await
            .expect("facets");
        assert_eq!(facets.genres, vec!["Sci-Fi".to_owned()]);
        assert_eq!(facets.tags, vec!["4K".to_owned(), "Christmas".to_owned()]);
    }

    /// One `save_item_values_for_items` call's items, each with its values.
    type ItemValuesBatch = Vec<(Uuid, Vec<(i32, String)>)>;

    /// An item store that records how `ItemValues` were written: each batched
    /// call's items with their values, and how many single-item calls came
    /// through.
    #[derive(Default)]
    struct ItemValueWrites {
        batches: std::sync::Mutex<Vec<ItemValuesBatch>>,
        singles: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ItemPersistenceService for ItemValueWrites {
        async fn delete_items(&self, _: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
            Ok(Vec::new())
        }
        async fn deletion_closure(&self, _: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn save_items(&self, _: &[BaseItemEntity]) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn set_primary_version_id(
            &self,
            _: Uuid,
            _: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn set_parent_id(&self, _: Uuid, _: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn set_collection_type(&self, _: Uuid, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn save_item_values(&self, _: Uuid, _: &[(i32, String)]) -> Result<(), ServiceError> {
            self.singles
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn save_item_values_for_items(
            &self,
            items: &[(Uuid, Vec<(i32, String)>)],
        ) -> Result<(), ServiceError> {
            self.batches.lock().expect("batches").push(items.to_vec());
            Ok(())
        }
        async fn save_item_images_if_unchanged(
            &self,
            _: Uuid,
            _: &[ferrofin_traits::options::ItemImageInfo],
            _: &[ferrofin_traits::options::ItemImageInfo],
        ) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn item_exists(&self, _: Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn set_ancestors(&self, _: Uuid, _: &[Uuid]) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn reattach_user_data(&self, _: &BaseItemEntity) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn update_inherited_values(&self) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A batch edit (a lock or rating cascade over a series) re-indexes the
    /// items' `ItemValues` in batched writes, as `UpdateOrInsertItems` saves
    /// them in its one transaction, not one writer transaction per item; the
    /// chunk size splits the batch. Each item keeps its own values, in the
    /// caller's order, and a row whose id is not a GUID is still skipped.
    #[tokio::test]
    async fn update_items_writes_the_item_values_in_batches() {
        let row = |id: u128, genres: &str| BaseItemEntity {
            id: Uuid::from_u128(id).to_string(),
            type_: "MediaBrowser.Controller.Entities.TV.Episode".to_owned(),
            genres: Some(genres.to_owned()),
            ..BaseItemEntity::default()
        };
        let not_a_guid = BaseItemEntity {
            id: "not-a-guid".to_owned(),
            ..row(0, "Drama")
        };
        let items = [
            row(0xE2, "Drama"),
            not_a_guid,
            row(0xE1, "Comedy|Drama"),
            row(0xE3, "News"),
        ];
        let written: ItemValuesBatch = [&items[0], &items[2], &items[3]]
            .into_iter()
            .map(|item| {
                (
                    Uuid::parse_str(&item.id).expect("guid"),
                    crate::library_scan::item_values_of(item),
                )
            })
            .collect();
        let db = test_db().await;
        for (chunk, expected) in [
            (None, vec![written.clone()]),
            (Some(2), vec![written[..2].to_vec(), written[2..].to_vec()]),
            (
                Some(0),
                written.iter().map(|one| vec![one.clone()]).collect(),
            ),
        ] {
            let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
                Arc::new(ItemTypeLookup::new());
            let store = Arc::new(ItemValueWrites::default());
            let mut mgr = FerrofinLibraryManager::new(
                Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
                Arc::new(FerrofinItemCountService::new(db.clone())),
                Arc::clone(&store) as _,
                Arc::new(FerrofinPeopleRepository::new(db.clone())),
            );
            if let Some(chunk) = chunk {
                mgr = mgr.with_item_values_write_chunk(chunk);
            }

            mgr.update_items(&items, None).await.expect("update");

            assert_eq!(
                store.singles.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "no per-item write"
            );
            let batches = store.batches.lock().expect("batches").clone();
            assert_eq!(batches, expected, "chunk {chunk:?}");
        }
    }

    /// C# re-derives `SortName` on every save of a loaded item: the mapper
    /// sets `ForcedSortName` after `SortName`, and that setter (like `Name`'s)
    /// nulls the cached key, so the save reads it back from `ForcedSortName` or
    /// the per-kind `CreateSortName()`. A metadata edit of the name, the sort
    /// title or an episode number therefore re-keys the row.
    #[tokio::test]
    async fn update_items_rederives_the_sort_name() {
        async fn stored(db: &Database, id: Uuid) -> Option<String> {
            crate::test_support::fetch_item(db, id).await.sort_name
        }
        /// Stores `key` as the row's `SortName` through the repository save,
        /// which keeps a key the caller supplies (the scanner's path).
        async fn keyed(db: &Database, id: Uuid, key: &str) {
            let mut row = crate::test_support::fetch_item(db, id).await;
            row.sort_name = Some(key.to_owned());
            FerrofinItemPersistenceService::new(db.clone())
                .save_items(std::slice::from_ref(&row))
                .await
                .expect("stored key");
        }
        let db = test_db().await;
        let mgr = manager(&db);
        let edit = |id: Uuid, change: fn(&mut BaseItemEntity)| {
            let mgr = &mgr;
            async move {
                let mut row = mgr.get_item_by_id(id).await.expect("read").expect("row");
                change(&mut row);
                mgr.update_items(std::slice::from_ref(&row), None)
                    .await
                    .expect("update");
            }
        };

        let movie = Uuid::from_u128(0x7C);
        seed_named_item(&db, movie, BaseItemKind::Movie, "Solaris").await;
        keyed(&db, movie, "solaris").await;
        edit(movie, |row| row.name = Some("The Matrix".to_owned())).await;
        assert_eq!(stored(&db, movie).await.as_deref(), Some("matrix"));
        edit(movie, |row| row.forced_sort_name = Some("Zed".to_owned())).await;
        assert_eq!(stored(&db, movie).await.as_deref(), Some("zed"));
        edit(movie, |row| row.forced_sort_name = None).await;
        assert_eq!(stored(&db, movie).await.as_deref(), Some("matrix"));

        // `Episode.CreateSortName`: the season and episode numbers lead, so a
        // renumbered episode leaves its old position.
        let episode = Uuid::from_u128(0x7D);
        seed_named_item(&db, episode, BaseItemKind::Episode, "Pilot").await;
        keyed(&db, episode, "001 - 0003 - Pilot").await;
        edit(episode, |row| {
            row.parent_index_number = Some(1);
            row.index_number = Some(4);
        })
        .await;
        assert_eq!(
            stored(&db, episode).await.as_deref(),
            Some("001 - 0004 - Pilot")
        );

        // A person sorts by the name as given, a sort title included.
        let person = Uuid::from_u128(0x7F);
        seed_named_item(&db, person, BaseItemKind::Person, "Alice Parity").await;
        edit(person, |row| {
            row.forced_sort_name = Some("Parity, Alice".to_owned());
        })
        .await;
        assert_eq!(stored(&db, person).await.as_deref(), Some("Parity, Alice"));
        edit(person, |row| row.forced_sort_name = None).await;
        assert_eq!(stored(&db, person).await.as_deref(), Some("Alice Parity"));

        // A channel's derived key needs its number, which the live TV store
        // holds and the row does not: the stored key is kept (the guide
        // refresh re-derives it). A sort title needs no number.
        let channel = Uuid::from_u128(0x7E);
        seed_named_item(&db, channel, BaseItemKind::LiveTvChannel, "One").await;
        keyed(&db, channel, "0000000001.00000-One").await;
        edit(channel, |row| row.name = Some("Uno".to_owned())).await;
        assert_eq!(
            stored(&db, channel).await.as_deref(),
            Some("0000000001.00000-One")
        );
        edit(channel, |row| row.forced_sort_name = Some("Zed".to_owned())).await;
        assert_eq!(stored(&db, channel).await.as_deref(), Some("zed"));
        edit(channel, |row| row.forced_sort_name = None).await;
        assert_eq!(
            stored(&db, channel).await.as_deref(),
            Some("zed"),
            "kept until the guide refresh re-derives it"
        );
    }

    /// The metadata editor's external ids reach the `BaseItemProviders` table and
    /// REPLACE what was there — the write behind C# `item.SetProviderIds(request.ProviderIds)`.
    #[tokio::test]
    async fn update_item_provider_ids_replaces_the_stored_set() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x7A);
        seed_named_item(&db, id, BaseItemKind::Movie, "Solaris").await;
        let mgr = manager(&db);

        mgr.update_item_provider_ids(id, &[("Tvdb".to_owned(), "1".to_owned())])
            .await
            .expect("seed");
        mgr.update_item_provider_ids(
            id,
            &[
                ("Imdb".to_owned(), "tt0069293".to_owned()),
                ("Tmdb".to_owned(), "593".to_owned()),
            ],
        )
        .await
        .expect("replace");

        let ids = mgr
            .get_item_list(&InternalItemsQuery {
                any_provider_id_equals: vec![("Imdb".to_owned(), "tt0069293".to_owned())],
                ..Default::default()
            })
            .await
            .expect("lookup by the new id");
        assert_eq!(ids.len(), 1, "the new id resolves the item");
        let stale = mgr
            .get_item_list(&InternalItemsQuery {
                any_provider_id_equals: vec![("Tvdb".to_owned(), "1".to_owned())],
                ..Default::default()
            })
            .await
            .expect("lookup by the replaced id");
        assert!(stale.is_empty(), "the replaced key is gone, not merged");
    }

    /// The editor's set goes through `SetProviderIds` (v12.4
    /// `ItemUpdateController.UpdateItem`): trimmed, an empty or invalid id
    /// dropped, a known name in its canonical spelling.
    #[tokio::test]
    async fn update_item_provider_ids_sanitizes_the_set() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x7B);
        seed_named_item(&db, id, BaseItemKind::Movie, "Heat").await;
        let mgr = manager(&db);

        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        mgr.update_item_provider_ids(
            id,
            &pairs(&[
                ("Imdb", " tt0113277 "),
                ("Tmdb", "nm0000123"),
                ("TmdbCollection", "   "),
                ("tvdb", "81189"),
                ("Custom", " x "),
            ]),
        )
        .await
        .expect("write");

        let store = FerrofinItemPersistenceService::new(db.clone());
        let mut stored = store
            .provider_ids_for_items(&[id])
            .await
            .expect("ids")
            .remove(&id)
            .unwrap_or_default();
        stored.sort();
        assert_eq!(
            stored,
            pairs(&[("Custom", "x"), ("Imdb", "tt0113277"), ("Tvdb", "81189")])
        );
    }

    #[tokio::test]
    async fn get_item_by_id_reads_seeded_row() {
        let db = test_db().await;
        let id = Uuid::from_u128(7);
        seed_named_item(&db, id, BaseItemKind::Movie, "Solaris").await;
        let mgr = manager(&db);

        let item = mgr.get_item_by_id(id).await.expect("read").expect("some");
        assert_eq!(item.name.as_deref(), Some("Solaris"));
        // A nil id short-circuits to None without hitting the pool.
        assert!(
            mgr.get_item_by_id(Uuid::nil())
                .await
                .expect("nil")
                .is_none()
        );
    }

    /// The lookup with its chain: the visibility service's one read for a user, the raw row
    /// with no chain without one, and `get_item_by_id_for_user`'s answer without the service
    /// (gl-982).
    #[tokio::test]
    async fn scoped_lookup_hands_back_the_chain_its_check_read() {
        let db = test_db().await;
        let data = tempfile::tempdir().unwrap();
        let [series, season] = [0x7401, 0x7402].map(Uuid::from_u128);
        seed_named_item(&db, series, BaseItemKind::Series, "Show").await;
        crate::test_support::seed_child_item(&db, season, BaseItemKind::Season, "S1", series).await;
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::from_u128(0x7403)).await;
        let base = manager(&db);
        let raw = base.get_item_by_id(season).await.unwrap();
        assert_eq!(
            base.get_item_by_id_for_user_with_chain(season, None)
                .await
                .unwrap(),
            raw.clone().map(|item| (item, Vec::new()))
        );
        assert!(
            base.get_item_by_id_for_user_with_chain(season, Some(&user))
                .await
                .is_err(),
            "no visibility service: the lookup's own refusal"
        );
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            Arc::new(crate::LocalizationManager::new("US")),
            data.path().to_string_lossy().into_owned(),
        ));
        let library = base.with_visibility(visibility);
        let (item, chain) = library
            .get_item_by_id_for_user_with_chain(season, Some(&user))
            .await
            .unwrap()
            .expect("visible");
        assert_eq!(Some(item), raw);
        let series_row = library.get_item_by_id(series).await.unwrap();
        assert!(chain.iter().any(|row| Some(row) == series_row.as_ref()));
    }

    #[tokio::test]
    async fn scoped_lookup_requires_visibility_and_keeps_raw_access() {
        let db = test_db().await;
        let id = Uuid::from_u128(71);
        seed_named_item(&db, id, BaseItemKind::Movie, "Scoped").await;
        let mgr = manager(&db);
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::from_u128(72)).await;
        assert!(
            mgr.get_item_by_id_for_user(id, None)
                .await
                .expect("raw")
                .is_some()
        );
        assert!(matches!(
            mgr.get_item_by_id_for_user(id, Some(&user)).await,
            Err(ferrofin_traits::error::ServiceError::Backend(_))
        ));
        assert!(
            mgr.get_item_by_id_for_user(Uuid::nil(), Some(&user))
                .await
                .expect("missing")
                .is_none()
        );
        let visible_item_ids = mgr.get_visible_item_ids(&[], &user).await.expect("empty");
        assert!(visible_item_ids.is_empty(), "{visible_item_ids:?}");
        assert!(mgr.get_visible_item_ids(&[id], &user).await.is_err());
    }

    /// The parental check over ids keeps the input order and drops what each
    /// rule rejects: a person carrying a blocked tag, a person rated above the
    /// user's limit, and an unrated movie of a blocked unrated category (a
    /// person is never blocked unrated); with a rule on, an unknown id too.
    /// With none on, allowed tags included (a person skips them), it reads no
    /// row, so even the unknown id comes back. Without a visibility service it
    /// refuses rather than allow every id.
    #[tokio::test]
    async fn parentally_allowed_ids_keep_the_order_and_drop_what_a_limit_rejects() {
        use ferrofin_db::enums::PreferenceKind;

        let db = test_db().await;
        let data = tempfile::tempdir().unwrap();
        let base = manager(&db);
        let mut user =
            crate::test_support::seed_user_with_defaults(&db, Uuid::from_u128(0x7301)).await;
        let [shown, tagged, rated, movie, missing] =
            [0x7302, 0x7303, 0x7304, 0x7305, 0x7306].map(Uuid::from_u128);
        seed_named_item(&db, shown, BaseItemKind::Person, "Shown").await;
        seed_named_item(&db, tagged, BaseItemKind::Person, "Tagged").await;
        seed_named_item(&db, rated, BaseItemKind::Person, "Rated").await;
        seed_named_item(&db, movie, BaseItemKind::Movie, "Unrated").await;
        let mut row = crate::test_support::fetch_item(&db, tagged).await;
        row.tags = Some("Private".into());
        crate::test_support::save_item(&db, &row).await;
        let mut row = crate::test_support::fetch_item(&db, rated).await;
        row.official_rating = Some("R".into());
        crate::test_support::save_item(&db, &row).await;
        let user_id = user.id.clone();
        let prefer = async |kind, values: &[&str]| {
            let values: Vec<String> = values.iter().map(|&v| v.to_owned()).collect();
            crate::user_entity_ext::set_preference(&db, &user_id, kind, &values)
                .await
                .unwrap();
        };
        assert!(
            base.get_parentally_allowed_item_ids(&[shown], &user)
                .await
                .is_err(),
            "no visibility service"
        );

        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            Arc::new(crate::LocalizationManager::new("US")),
            data.path().to_string_lossy().into_owned(),
        ));
        let library = base.with_visibility(visibility);
        let ids = [tagged, missing, rated, movie, shown];
        let allowed = async |user: &ferrofin_db::entities::users::UserEntity| {
            library
                .get_parentally_allowed_item_ids(&ids, user)
                .await
                .unwrap()
        };
        assert_eq!(allowed(&user).await, ids, "no limit");
        prefer(PreferenceKind::AllowedTags, &["kids"]).await;
        assert_eq!(allowed(&user).await, ids, "allowed tags only");

        prefer(PreferenceKind::BlockedTags, &["private"]).await;
        assert_eq!(allowed(&user).await, [rated, movie, shown], "a blocked tag");
        prefer(PreferenceKind::BlockedTags, &[]).await;

        // R scores 17, above PG-13's 13.
        user.max_parental_rating_score = Some(13);
        assert_eq!(
            allowed(&user).await,
            [tagged, movie, shown],
            "a rating limit"
        );
        user.max_parental_rating_score = None;

        prefer(PreferenceKind::BlockUnratedItems, &["Movie"]).await;
        assert_eq!(
            allowed(&user).await,
            [tagged, rated, shown],
            "unrated movies"
        );

        let parentally_allowed_item_ids = library
            .get_parentally_allowed_item_ids(&[], &user)
            .await
            .unwrap();
        assert!(
            parentally_allowed_item_ids.is_empty(),
            "{parentally_allowed_item_ids:?}"
        );
    }

    #[tokio::test]
    async fn swap_images_rejects_non_multiple_type_and_swaps_backdrops() {
        let db = test_db().await;
        let item = Uuid::from_u128(0xA100);
        seed_named_item(&db, item, BaseItemKind::Movie, "Swappable").await;
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one.jpg"), dir.path().join("two.jpg"));
        std::fs::write(&one, "ONE").unwrap();
        std::fs::write(&two, "TWO").unwrap();
        for (n, path) in [(0u128, &one), (1, &two)] {
            sql::query(
                r#"INSERT INTO "BaseItemImageInfos"
                    ("Id", "Blurhash", "DateModified", "Height", "ImageType", "ItemId", "Path", "Width")
                    VALUES (?1, NULL, NULL, 0, 2, ?2, ?3, 0)"#,
            )
            .bind(ferrofin_db::store::guid_to_db(Uuid::from_u128(0xA110 + n)))
            .bind(ferrofin_db::store::guid_to_db(item))
            .bind(path.to_string_lossy().as_ref())
            .execute(db.writer())
            .await
            .expect("insert backdrop");
        }
        let mgr = manager(&db);

        // Primary does not allow multiple images → InvalidInput (the 400).
        let err = mgr
            .swap_images(item, ImageType::Primary, 0, 1)
            .await
            .expect_err("primary rejected");
        assert!(matches!(err, ServiceError::InvalidInput(_)));

        // Backdrop is reorderable and the swap goes through to the repository.
        assert!(
            mgr.swap_images(item, ImageType::Backdrop, 0, 1)
                .await
                .expect("swap")
        );
        // The files trade contents; each slot keeps its path.
        assert_eq!(std::fs::read_to_string(&one).unwrap(), "TWO");
        assert_eq!(std::fs::read_to_string(&two).unwrap(), "ONE");
        let images = mgr.get_item_images(item).await.expect("images");
        assert_eq!(images[0].path, one.to_string_lossy());
        assert_eq!(images[1].path, two.to_string_lossy());
    }

    /// A primary `Movie` with one local version, as the scan stores them.
    async fn primary_with_local_version(db: &Database) -> (Uuid, Uuid) {
        let (primary, version) = (Uuid::from_u128(0x5E_0001), Uuid::from_u128(0x5E_0002));
        seed_named_item(db, primary, BaseItemKind::Movie, "Heat").await;
        seed_named_item(db, version, BaseItemKind::Movie, "Heat").await;
        let mut row = crate::test_support::fetch_item(db, primary).await;
        row.path = Some("/m/Heat/Heat.mkv".to_owned());
        row.data = Some(r#"{"LocalAlternateVersions":["/m/Heat/Heat - 4K.mkv"]}"#.to_owned());
        crate::test_support::save_item(db, &row).await;
        let mut row = crate::test_support::fetch_item(db, version).await;
        row.path = Some("/m/Heat/Heat - 4K.mkv".to_owned());
        row.owner_id = Some(guid_to_db(primary));
        row.primary_version_id = Some(guid_to_db(primary));
        crate::test_support::save_item(db, &row).await;
        (primary, version)
    }

    /// The API edit paths are saves of the primary, so its local version
    /// takes what changed (`Video.UpdateToRepositoryAsync`): the edited
    /// columns, the replaced provider ids, the reordered images.
    #[tokio::test]
    async fn an_edit_of_a_primary_reaches_its_local_version() {
        let db = test_db().await;
        let (primary, version) = primary_with_local_version(&db).await;
        let mgr = manager(&db);

        let mut row = crate::test_support::fetch_item(&db, primary).await;
        row.overview = Some("Edited.".to_owned());
        row.genres = Some("Crime".to_owned());
        mgr.update_items(std::slice::from_ref(&row), None)
            .await
            .expect("update");
        let v = crate::test_support::fetch_item(&db, version).await;
        assert_eq!(v.overview.as_deref(), Some("Edited."));
        assert_eq!(v.genres.as_deref(), Some("Crime"));

        mgr.update_item_provider_ids(primary, &[("Imdb".to_owned(), "tt0113277".to_owned())])
            .await
            .expect("ids");
        let store = FerrofinItemPersistenceService::new(db.clone());
        let ids = store
            .provider_ids_for_items(&[version])
            .await
            .expect("version ids");
        assert_eq!(
            ids.get(&version).cloned().unwrap_or_default(),
            [("Imdb".to_owned(), "tt0113277".to_owned())]
        );

        let backdrop = |path: &str| ferrofin_traits::options::ItemImageInfo {
            path: path.to_owned(),
            image_type: ImageType::Backdrop,
            date_modified: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
            width: 0,
            height: 0,
            blur_hash: None,
        };
        // `SwapImagesAsync` exchanges the two files' contents; the rows keep
        // their paths.
        let dir = tempfile::tempdir().expect("tmp");
        let (one, two) = (dir.path().join("one.jpg"), dir.path().join("two.jpg"));
        std::fs::write(&one, b"ONE").expect("one");
        std::fs::write(&two, b"TWO").expect("two");
        let (one, two) = (
            one.to_string_lossy().into_owned(),
            two.to_string_lossy().into_owned(),
        );
        store
            .save_item_images(primary, &[backdrop(&one), backdrop(&two)])
            .await
            .expect("images");
        mgr.swap_images(primary, ImageType::Backdrop, 0, 1)
            .await
            .expect("swap");
        assert_eq!(std::fs::read(&one).expect("one"), b"TWO");
        assert_eq!(std::fs::read(&two).expect("two"), b"ONE");
        let paths = |id: Uuid| {
            let mgr = &mgr;
            async move {
                mgr.get_item_images(id)
                    .await
                    .expect("images")
                    .into_iter()
                    .map(|i| i.path)
                    .collect::<Vec<_>>()
            }
        };
        let theirs = paths(primary).await;
        assert_eq!(theirs, [one.clone(), two.clone()]);
        assert_eq!(
            paths(version).await,
            theirs,
            "the version holds the primary's images, in its order"
        );
    }

    #[tokio::test]
    async fn query_items_returns_matching_rows() {
        let db = test_db().await;
        // Ids avoid 1 (the query translator's placeholder row id).
        let a = Uuid::from_u128(0x101);
        let b = Uuid::from_u128(0x102);
        seed_named_item(&db, a, BaseItemKind::Movie, "MovieA").await;
        seed_named_item(&db, b, BaseItemKind::Movie, "MovieB").await;
        set_clean_name(&db, a, "MovieA").await;
        set_clean_name(&db, b, "MovieB").await;
        seed_item(&db, Uuid::from_u128(0x103), BaseItemKind::Episode).await;
        let mgr = manager(&db);

        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            name_contains: Some("Movie".to_owned()),
            ..Default::default()
        };
        let result = mgr.query_items(&query).await.expect("query");
        assert_eq!(result.items.len(), 2);
    }

    #[tokio::test]
    async fn delete_item_removes_the_row() {
        let db = test_db().await;
        let id = Uuid::from_u128(9);
        seed_item(&db, id, BaseItemKind::Movie).await;
        let mgr = manager(&db);

        mgr.delete_item(id, &DeleteOptions::default())
            .await
            .expect("delete");
        assert!(mgr.get_item_by_id(id).await.expect("read").is_none());
    }

    /// gl-1577: a refresh holds its item from its start to its last save
    /// (`ProviderManager::lock_item_refresh`), and an edit around its read and
    /// save (`ProviderManager::lock_item_metadata`). A delete made meanwhile
    /// waits for either, so neither saves the deleted item back.
    #[rstest::rstest]
    #[case::refresh(true)]
    #[case::edit(false)]
    #[tokio::test]
    async fn delete_item_waits_for_a_running_refresh_or_edit_of_the_item(
        #[case] refresh_lock: bool,
    ) {
        use ferrofin_traits::providers::ProviderManager as _;
        let db = test_db().await;
        let id = Uuid::from_u128(0x1577);
        seed_named_item(&db, id, BaseItemKind::BoxSet, "Collection").await;
        let providers = Arc::new(ferrofin_providers::LocalProviderManager::default());
        let mgr = Arc::new(manager(&db).with_providers(providers.clone()));

        // The writer loads the row, the delete is made while it runs…
        let writer = if refresh_lock {
            providers.lock_item_refresh(id).await
        } else {
            providers.lock_item_metadata(id).await
        };
        let loaded = mgr.get_item_by_id(id).await.expect("read").expect("row");
        let mut delete = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move { mgr.delete_item(id, &DeleteOptions::default()).await }
        });
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut delete).await;
        // …then the writer saves the row it loaded and lets go.
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(std::slice::from_ref(&loaded))
            .await
            .expect("the writer's save");
        drop(writer);
        let waited = early.is_err();
        match early {
            Ok(joined) => joined,
            Err(_) => delete.await,
        }
        .expect("join")
        .expect("delete");
        assert!(
            mgr.get_item_by_id(id).await.expect("read").is_none(),
            "the writer's save brought the deleted item back"
        );
        assert!(waited, "the delete ran while the writer held the item");
    }

    /// The structural rows are refused for every caller, an API key's delete
    /// (`allow_item_by_name`) included; a by-name row for every other caller.
    #[tokio::test]
    async fn delete_item_refuses_the_structural_and_by_name_rows() {
        let db = test_db().await;
        let mgr = manager(&db);
        let root = Uuid::from_u128(0x5001);
        seed_named_item(&db, root, BaseItemKind::UserRootFolder, "Media Folders").await;
        let library = Uuid::from_u128(0x5002);
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, "Movies").await;
        let year = Uuid::from_u128(0x5003);
        seed_named_item(&db, year, BaseItemKind::Year, "1999").await;
        let api_key = DeleteOptions {
            allow_item_by_name: true,
            ..DeleteOptions::default()
        };
        for (id, options) in [
            (root, DeleteOptions::default()),
            (library, DeleteOptions::default()),
            (year, DeleteOptions::default()),
            (root, api_key),
            (library, api_key),
        ] {
            let err = mgr.delete_item(id, &options).await.expect_err("refused");
            assert!(matches!(err, ServiceError::Unauthorized(_)), "{err}");
            assert!(mgr.get_item_by_id(id).await.expect("read").is_some());
        }
    }

    #[tokio::test]
    async fn queue_library_scan_is_a_successful_no_op() {
        let db = test_db().await;
        let mgr = manager(&db);
        mgr.queue_library_scan().await.expect("queue");
        mgr.run_library_scan(ScanTrigger::Schedule, None)
            .await
            .expect("run");
        mgr.shutdown_scans().await;
    }

    /// A folder refresh's options cannot be honoured without a scanner: the
    /// request is refused, as the trait promises, rather than silently
    /// dropped.
    #[tokio::test]
    async fn queue_refresh_scan_without_a_scanner_is_refused() {
        let db = test_db().await;
        let err = manager(&db)
            .queue_refresh_scan(ScanTarget::All, &MetadataRefreshOptions::default())
            .await
            .expect_err("refused");
        assert!(matches!(err, ServiceError::Backend(_)), "{err}");
    }

    #[tokio::test]
    async fn get_named_item_resolves_by_clean_name() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x201);
        seed_named_item(&db, id, BaseItemKind::Genre, "Science Fiction").await;
        set_clean_name(&db, id, "Science Fiction").await;
        // A different-kind row with the same name must not be returned.
        let other = Uuid::from_u128(0x202);
        seed_named_item(&db, other, BaseItemKind::Studio, "Science Fiction").await;
        set_clean_name(&db, other, "Science Fiction").await;
        let mgr = manager(&db);

        let found = mgr
            .get_named_item(BaseItemKind::Genre, "Science Fiction")
            .await
            .expect("lookup")
            .expect("some");
        assert_eq!(Uuid::parse_str(&found.id).expect("uuid"), id);
        assert_eq!(found.name.as_deref(), Some("Science Fiction"));
    }

    #[tokio::test]
    async fn get_named_items_batches_and_preserves_order() {
        let db = test_db().await;
        let scifi = Uuid::from_u128(0x211);
        let drama = Uuid::from_u128(0x212);
        seed_named_item(&db, scifi, BaseItemKind::Genre, "Science Fiction").await;
        set_clean_name(&db, scifi, "Science Fiction").await;
        seed_named_item(&db, drama, BaseItemKind::Genre, "Drama").await;
        set_clean_name(&db, drama, "Drama").await;
        // A same-name row of a different kind must not leak into Genre results.
        let studio = Uuid::from_u128(0x213);
        seed_named_item(&db, studio, BaseItemKind::Studio, "Drama").await;
        set_clean_name(&db, studio, "Drama").await;
        let mgr = manager(&db);

        // Order follows the input, unresolved names become None, and the
        // wrong-kind "Drama" studio is excluded.
        let names = vec![
            "Drama".to_owned(),
            "Nope".to_owned(),
            "Science Fiction".to_owned(),
        ];
        let got = mgr
            .get_named_items(BaseItemKind::Genre, &names)
            .await
            .expect("batch lookup");
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[0].as_ref().and_then(|e| Uuid::parse_str(&e.id).ok()),
            Some(drama)
        );
        assert!(got[1].is_none());
        assert_eq!(
            got[2].as_ref().and_then(|e| Uuid::parse_str(&e.id).ok()),
            Some(scifi)
        );

        // Empty input yields an empty result without a query.
        let named_items = mgr
            .get_named_items(BaseItemKind::Genre, &[])
            .await
            .expect("empty");
        assert!(named_items.is_empty(), "{named_items:?}");
    }

    /// Two rows of the SAME kind sharing a `CleanName` must resolve to the same
    /// id every time — the resolver keeps the FIRST match.
    ///
    /// The seeded rows have `SortName IS NULL`, so the resolver's bare
    /// `ORDER BY SortName` is a total tie among duplicates and the row order is
    /// whatever the sorter emits. Keeping the first match is what makes the
    /// answer stable and makes it agree with `get_named_items`. Flipping
    /// `or_insert` to `insert` (last-match-wins) passed all 4,221 other tests.
    /// (A `Person` is read by id instead, gl-1079.)
    #[tokio::test]
    async fn duplicate_names_of_one_kind_resolve_to_the_first_match() {
        let db = test_db().await;
        for n in [0x230u128, 0x231, 0x232] {
            let id = Uuid::from_u128(n);
            seed_named_item(&db, id, BaseItemKind::Genre, "Jane Doe").await;
            set_clean_name(&db, id, "Jane Doe").await;
        }
        let mgr = manager(&db);

        let first = mgr
            .get_named_item_ids(BaseItemKind::Genre, &["Jane Doe".to_owned()])
            .await
            .expect("ids");
        assert_eq!(first.len(), 1, "one name in, one slot out");
        let resolved = first[0].expect("the name resolves");

        // It must be the same id the row-returning resolver picks...
        let rows = mgr
            .get_named_items(BaseItemKind::Genre, &["Jane Doe".to_owned()])
            .await
            .expect("rows");
        assert_eq!(
            rows[0].as_ref().map(|r| r.id.clone()),
            Some(ferrofin_db::store::guid_to_db(resolved)),
            "the id-only and row-returning resolvers must agree on the duplicate"
        );

        // ...and it must not drift between calls.
        for round in 0..5 {
            let again = mgr
                .get_named_item_ids(BaseItemKind::Genre, &["Jane Doe".to_owned()])
                .await
                .expect("ids");
            assert_eq!(
                again[0].as_ref(),
                Some(&resolved),
                "round {round}: the resolved id must be stable across calls"
            );
        }
    }

    /// gl-1079: `GetPerson(name)` reads the item at the id that spelling
    /// derives. Two rows sharing a clean name, as an adopted Jellyfin database
    /// holds them, are two people to every person read: the listing, the
    /// single lookup and the DTO's id-only lookup. Before, each name read the
    /// first row with the clean name, so the listing showed one spelling twice.
    #[tokio::test]
    async fn person_reads_take_each_spellings_own_row() {
        let db = test_db().await;
        let people_root = tempfile::tempdir().expect("people root");
        let mode = crate::item_type_lookup::IdDerivation::Jellyfin {
            program_data_path: None,
        };
        let root = people_root.path().to_string_lossy().into_owned();
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        let mgr = FerrofinLibraryManager::new(
            Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
            Arc::new(FerrofinItemCountService::new(db.clone())),
            Arc::new(FerrofinItemPersistenceService::new(db.clone())),
            Arc::new(
                FerrofinPeopleRepository::new(db.clone()).with_identity(mode.clone(), root.clone()),
            ),
        );
        let spellings = ["H Jon Benjamin".to_owned(), "H. Jon Benjamin".to_owned()];
        let movie = Uuid::from_u128(0x1079);
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let mut ids = Vec::new();
        for (offset, name) in (1u128..).zip(&spellings) {
            let id = crate::item_type_lookup::person_item_id(&mode, &root, name).expect("id");
            seed_named_item(&db, id, BaseItemKind::Person, name).await;
            set_clean_name(&db, id, name).await;
            crate::people_repository::seed_credit(
                &db,
                movie,
                Uuid::from_u128(0x1079 + offset),
                name,
            )
            .await;
            ids.push(id);
        }

        let rows = mgr
            .get_named_items(BaseItemKind::Person, &spellings)
            .await
            .expect("rows");
        let row_ids: Vec<Option<String>> = rows
            .iter()
            .map(|r| r.as_ref().map(|r| r.id.clone()))
            .collect();
        let expected: Vec<Option<String>> = ids.iter().map(|id| Some(guid_to_db(*id))).collect();
        assert_eq!(row_ids, expected);
        assert_eq!(
            mgr.get_named_item_ids(BaseItemKind::Person, &spellings)
                .await
                .expect("ids"),
            ids.iter().copied().map(Some).collect::<Vec<_>>()
        );
        let second = mgr
            .get_named_item(BaseItemKind::Person, " H. Jon Benjamin ")
            .await
            .expect("lookup")
            .expect("the second spelling resolves");
        assert_eq!(second.name.as_deref(), Some("H. Jon Benjamin"));

        let page = mgr
            .get_people_items(&InternalPeopleQuery::default())
            .await
            .expect("people");
        let names: Vec<Option<&str>> = page.items.iter().map(|p| p.name.as_deref()).collect();
        assert_eq!(names, [Some("H Jon Benjamin"), Some("H. Jon Benjamin")]);
    }

    // The id-only twin of the batch resolver: the DTO prefetch resolves a page's
    // whole cast through it and reads nothing but the id, so it must agree with
    // `get_named_items` slot for slot — same order, same wrong-kind exclusion,
    // same `None` for an unresolved name, same blank-name handling — while
    // never materializing a row.
    #[tokio::test]
    async fn get_named_item_ids_matches_get_named_items_slot_for_slot() {
        let db = test_db().await;
        // The same-name row of a WRONG kind is seeded first, so it would win the
        // first-match-wins lookup if the kind filter were ever dropped.
        let studio = Uuid::from_u128(0x220);
        seed_named_item(&db, studio, BaseItemKind::Studio, "Drama").await;
        set_clean_name(&db, studio, "Drama").await;
        let scifi = Uuid::from_u128(0x221);
        let drama = Uuid::from_u128(0x222);
        seed_named_item(&db, scifi, BaseItemKind::Genre, "Science Fiction").await;
        set_clean_name(&db, scifi, "Science Fiction").await;
        seed_named_item(&db, drama, BaseItemKind::Genre, "Drama").await;
        set_clean_name(&db, drama, "Drama").await;
        let mgr = manager(&db);

        // Untrimmed, blank and differently-cased names exercise the same
        // normalization both paths apply before the CleanName join.
        let names = vec![
            "  Drama ".to_owned(),
            "Nope".to_owned(),
            "   ".to_owned(),
            "science fiction".to_owned(),
        ];
        let ids = mgr
            .get_named_item_ids(BaseItemKind::Genre, &names)
            .await
            .expect("id lookup");
        assert_eq!(ids, vec![Some(drama), None, None, Some(scifi)]);

        // And it agrees with the row-returning form it replaces.
        let rows = mgr
            .get_named_items(BaseItemKind::Genre, &names)
            .await
            .expect("row lookup");
        let from_rows: Vec<Option<Uuid>> = rows
            .into_iter()
            .map(|r| r.and_then(|e| Uuid::parse_str(&e.id).ok()))
            .collect();
        assert_eq!(ids, from_rows);

        // Empty input yields an empty result without a query; a blank name is a
        // slot that resolves to nothing rather than a dropped slot.
        let named_item_ids = mgr
            .get_named_item_ids(BaseItemKind::Genre, &[])
            .await
            .expect("empty");
        assert!(named_item_ids.is_empty(), "{named_item_ids:?}");
        assert_eq!(
            mgr.get_named_item_ids(BaseItemKind::Genre, &[String::new(), " ".to_owned()])
                .await
                .expect("blank"),
            vec![None, None]
        );
    }

    #[tokio::test]
    async fn get_ancestors_walks_parent_chain_nearest_first() {
        let db = test_db().await;
        // grandparent <- parent <- child
        let grandparent = Uuid::from_u128(0x301);
        let parent = Uuid::from_u128(0x302);
        let child = Uuid::from_u128(0x303);
        seed_named_item(&db, grandparent, BaseItemKind::Folder, "Library").await;
        seed_named_item(&db, parent, BaseItemKind::Series, "Show").await;
        seed_named_item(&db, child, BaseItemKind::Episode, "Pilot").await;
        for (id, parent_id) in [(child, parent), (parent, grandparent)] {
            sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .bind(ferrofin_db::store::guid_to_db(parent_id))
                .execute(db.writer())
                .await
                .expect("set parent");
        }
        let mgr = manager(&db);

        let ancestors = mgr
            .get_ancestors(child)
            .await
            .expect("ancestors")
            .expect("item exists");
        // Nearest parent first, then its parent — the seed item is excluded.
        assert_eq!(ancestors.len(), 2);
        assert_eq!(Uuid::parse_str(&ancestors[0].id).expect("uuid"), parent);
        assert_eq!(
            Uuid::parse_str(&ancestors[1].id).expect("uuid"),
            grandparent
        );

        // A root item (no parent) yields an empty list, not None.
        let roots = mgr
            .get_ancestors(grandparent)
            .await
            .expect("ancestors")
            .expect("item exists");
        assert!(roots.is_empty(), "{roots:?}");

        // A missing item yields None so the API maps it to 404.
        assert!(
            mgr.get_ancestors(Uuid::from_u128(0x3ff))
                .await
                .expect("missing")
                .is_none()
        );
    }

    #[tokio::test]
    async fn get_ancestors_cycle_terminates_and_deduplicates() {
        let db = test_db().await;
        let a = Uuid::from_u128(0x401);
        let b = Uuid::from_u128(0x402);
        let child = Uuid::from_u128(0x403);
        seed_named_item(&db, a, BaseItemKind::Folder, "A").await;
        seed_named_item(&db, b, BaseItemKind::Folder, "B").await;
        seed_named_item(&db, child, BaseItemKind::Episode, "C").await;
        // child -> A -> B -> A (cycle)
        for (id, parent_id) in [(child, a), (a, b), (b, a)] {
            sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .bind(ferrofin_db::store::guid_to_db(parent_id))
                .execute(db.writer())
                .await
                .expect("set parent");
        }
        let mgr = manager(&db);
        let anc = mgr
            .get_ancestors(child)
            .await
            .expect("anc")
            .expect("exists");
        let ids: Vec<Uuid> = anc
            .iter()
            .map(|r| Uuid::parse_str(&r.id).expect("uuid"))
            .collect();
        assert_eq!(ids, vec![a, b], "cycle must deduplicate, nearest-first");
    }

    #[tokio::test]
    async fn get_named_item_missing_is_none() {
        let db = test_db().await;
        let mgr = manager(&db);
        assert!(
            mgr.get_named_item(BaseItemKind::Genre, "Nope")
                .await
                .expect("lookup")
                .is_none()
        );
        // A blank name short-circuits to None.
        assert!(
            mgr.get_named_item(BaseItemKind::Genre, "   ")
                .await
                .expect("blank")
                .is_none()
        );
    }

    #[tokio::test]
    async fn get_music_genres_counts_referencing_items() {
        let db = test_db().await;
        // A MusicGenre by-name row plus a song that references it.
        let genre_id = Uuid::from_u128(0x301);
        seed_named_item(&db, genre_id, BaseItemKind::MusicGenre, "Jazz").await;
        set_clean_name(&db, genre_id, "Jazz").await;
        let song = Uuid::from_u128(0x302);
        seed_named_item(&db, song, BaseItemKind::Audio, "Blue in Green").await;
        seed_item_genre(&db, song, "Jazz").await;
        let mgr = manager(&db);

        let result = mgr
            .get_music_genres(&InternalItemsQuery::default())
            .await
            .expect("music genres");
        let jazz = result
            .items
            .iter()
            .find(|iwc| iwc.item.name.as_deref() == Some("Jazz"))
            .expect("jazz present");
        assert_eq!(jazz.counts.item_count, 1);
    }

    #[tokio::test]
    async fn get_media_stream_languages_reads_distinct_codes() {
        use ferrofin_model::entities::MediaStreamType;
        let db = test_db().await;
        let item = Uuid::from_u128(0x501);
        seed_item(&db, item, BaseItemKind::Movie).await;
        // One English audio stream plus one with no language (→ 'und').
        for (idx, lang) in [(0_i64, Some("eng")), (1, None)] {
            sql::query(
                r#"INSERT INTO "MediaStreamInfos"
                   ("ItemId", "StreamIndex", "IsDefault", "IsExternal", "IsForced",
                    "StreamType", "Language")
                   VALUES (?1, ?2, 0, 0, 0, 0, ?3)"#,
            )
            .bind(ferrofin_db::store::guid_to_db(item))
            .bind(idx)
            .bind(lang)
            .execute(db.writer())
            .await
            .expect("insert stream");
        }
        let mgr = manager(&db);

        let mut langs = mgr
            .get_media_stream_languages(MediaStreamType::Audio, &InternalItemsQuery::default())
            .await
            .expect("languages");
        langs.sort();
        assert_eq!(langs, vec!["eng".to_owned(), "und".to_owned()]);
    }

    #[tokio::test]
    async fn get_album_artists_returns_artist_rows() {
        let db = test_db().await;
        // A song credits "Miles Davis" as album artist (ItemValues type 1), and the
        // browsable by-name row is materialized sharing the value id — the shape the
        // by-name aggregate now requires (a value referenced by an in-scope item).
        let value_id = ferrofin_db::store::guid_to_db(Uuid::from_u128(0x401));
        let song = Uuid::from_u128(0x402);
        seed_named_item(&db, song, BaseItemKind::Audio, "So What").await;
        sql::query(
            r#"INSERT INTO "ItemValues" ("ItemValueId","Type","Value","CleanValue")
               VALUES (?1, 1, 'Miles Davis', 'miles davis')"#,
        )
        .bind(&value_id)
        .execute(db.writer())
        .await
        .expect("value");
        sql::query(r#"INSERT INTO "ItemValuesMap" ("ItemId","ItemValueId") VALUES (?1,?2)"#)
            .bind(ferrofin_db::store::guid_to_db(song))
            .bind(&value_id)
            .execute(db.writer())
            .await
            .expect("map");
        sql::query(
            r#"INSERT INTO "BaseItems"
               ("Id","Type","Name","CleanName","IsFolder","IsInMixedFolder",
                "IsLocked","IsMovie","IsRepeat","IsSeries","IsVirtualItem")
               VALUES (?1,'MediaBrowser.Controller.Entities.Audio.MusicArtist',
                       'Miles Davis','miles davis',0,0,0,0,0,0,0)"#,
        )
        .bind(&value_id)
        .execute(db.writer())
        .await
        .expect("by-name row");
        let mgr = manager(&db);

        let result = mgr
            .get_album_artists(&InternalItemsQuery::default())
            .await
            .expect("album artists");
        assert!(
            result
                .items
                .iter()
                .any(|iwc| iwc.item.name.as_deref() == Some("Miles Davis"))
        );
    }

    #[tokio::test]
    async fn get_user_root_folder_resolves_the_root_row() {
        let db = test_db().await;
        let mgr = manager(&db);

        // With no root row materialized, the default resolves to None.
        assert!(mgr.get_user_root_folder().await.expect("none").is_none());

        // Once a UserRootFolder row exists, it is returned.
        let root = Uuid::from_u128(0x5001);
        seed_named_item(&db, root, BaseItemKind::UserRootFolder, "Media Folders").await;
        let resolved = mgr
            .get_user_root_folder()
            .await
            .expect("root")
            .expect("some");
        assert_eq!(Uuid::parse_str(&resolved.id).expect("uuid"), root);
    }

    /// With the provisioners wired (the composition root's shape), the root is
    /// created on first use and a `Year` lookup creates the year — Jellyfin's
    /// `GetUserRootFolder()` / `GetYear` on a database that has neither.
    #[tokio::test]
    async fn root_and_years_are_created_on_first_use() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let persistence: Arc<dyn ItemPersistenceService> =
            Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let mode = crate::item_type_lookup::IdDerivation::Jellyfin {
            program_data_path: Some(tmp.path().to_string_lossy().into_owned()),
        };
        let mgr = manager(&db)
            .with_user_root(crate::user_root_folder::UserRootFolderStore::new(
                Arc::clone(&persistence),
                mode.clone(),
                tmp.path().join("root/default"),
            ))
            .with_years(crate::years::YearStore::new(
                persistence,
                mode,
                tmp.path().join("metadata/Year"),
            ));

        let root = mgr
            .get_user_root_folder()
            .await
            .expect("root")
            .expect("created on first use");
        assert_eq!(root.name.as_deref(), Some("Media Folders"));
        assert!(tmp.path().join("root/default").is_dir());

        // A year with no item and no row resolves (and now exists); a
        // non-year name of the kind does not.
        let year = mgr
            .get_named_item(BaseItemKind::Year, "1999")
            .await
            .expect("year")
            .expect("created on demand");
        assert_eq!(year.name.as_deref(), Some("1999"));
        assert!(tmp.path().join("metadata/Year/1999").is_dir());
        assert!(
            mgr.get_named_item(BaseItemKind::Year, "not-a-year")
                .await
                .expect("lookup")
                .is_none()
        );
        // The batch form fills every slot, reusing the row it already made.
        let batch = mgr
            .get_named_items(BaseItemKind::Year, &["1999".to_owned(), "2004".to_owned()])
            .await
            .expect("batch");
        assert_eq!(batch.len(), 2);
        assert_eq!(
            batch[0].as_ref().map(|r| r.id.clone()),
            Some(year.id.clone()),
            "the existing row is reused"
        );
        assert!(batch[1].is_some(), "the second year was created");
        let years = mgr
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Year],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("list");
        assert_eq!(years.len(), 2);

        // Two requests at once for years with no item: both get them.
        let names = ["2010".to_owned(), "2011".to_owned()];
        let (one, two) = tokio::join!(
            mgr.get_named_items(BaseItemKind::Year, &names),
            mgr.get_named_items(BaseItemKind::Year, &names),
        );
        let ids = |rows: Vec<Option<BaseItemEntity>>| -> Vec<Option<String>> {
            rows.into_iter().map(|row| Some(row?.id)).collect()
        };
        let (one, two) = (ids(one.expect("one")), ids(two.expect("two")));
        assert!(one.iter().all(Option::is_some), "{one:?}");
        assert_eq!(one, two);
    }

    /// Sets a row's `Width` column so the merge primary-selection heuristic has a
    /// deterministic winner.
    async fn set_width(db: &Database, id: Uuid, width: i64) {
        sql::query(r#"UPDATE "BaseItems" SET "Width" = ?1 WHERE "Id" = ?2"#)
            .bind(width)
            .bind(ferrofin_db::store::guid_to_db(id))
            .execute(db.writer())
            .await
            .expect("set width");
    }

    #[tokio::test]
    async fn merge_versions_links_alternates_to_widest_primary() {
        let db = test_db().await;
        let wide = Uuid::from_u128(0x301);
        let narrow = Uuid::from_u128(0x302);
        seed_item(&db, wide, BaseItemKind::Movie).await;
        seed_item(&db, narrow, BaseItemKind::Movie).await;
        set_width(&db, wide, 1920).await;
        set_width(&db, narrow, 640).await;
        let mgr = manager(&db);

        mgr.merge_versions(&[narrow, wide]).await.expect("merge");

        // The widest becomes the primary (its own pointer stays null); the narrow
        // one points at it.
        let primary = mgr.get_item_by_id(wide).await.expect("read").expect("some");
        assert_eq!(primary.primary_version_id, None);
        let alt = mgr
            .get_item_by_id(narrow)
            .await
            .expect("read")
            .expect("some");
        assert_eq!(
            alt.primary_version_id
                .as_deref()
                .and_then(|s| Uuid::parse_str(s).ok()),
            Some(wide)
        );
    }

    /// `VideosController.MergeVersions` puts 3D and disc (non-`VideoFile`)
    /// videos after plain files before it compares widths.
    #[tokio::test]
    async fn merge_versions_demotes_3d_and_disc_copies_below_a_plain_file() {
        let db = test_db().await;
        let three_d = Uuid::from_u128(0x311);
        let disc = Uuid::from_u128(0x312);
        let plain = Uuid::from_u128(0x313);
        let blob = |id| {
            if id == three_d {
                r#"{"Video3DFormat":"HalfSideBySide"}"#
            } else if id == disc {
                r#"{"VideoType":"BluRay"}"#
            } else {
                "{}"
            }
        };
        for (id, width) in [(three_d, 3840), (disc, 1920), (plain, 1280)] {
            crate::test_support::seed_item_with_data(&db, id, BaseItemKind::Movie, "", blob(id))
                .await;
            set_width(&db, id, width).await;
        }
        let mgr = manager(&db);

        mgr.merge_versions(&[three_d, disc, plain])
            .await
            .expect("merge");

        let pointer = |row: Option<BaseItemEntity>| {
            row.expect("some")
                .primary_version_id
                .as_deref()
                .and_then(|s| Uuid::parse_str(s).ok())
        };
        assert_eq!(
            pointer(mgr.get_item_by_id(plain).await.expect("read")),
            None
        );
        for id in [three_d, disc] {
            assert_eq!(
                pointer(mgr.get_item_by_id(id).await.expect("read")),
                Some(plain),
                "the wider 3D or disc copy is an alternate of the plain file"
            );
        }
    }

    #[tokio::test]
    async fn merge_versions_rejects_single_id() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x303);
        seed_item(&db, id, BaseItemKind::Movie).await;
        let mgr = manager(&db);

        let err = mgr.merge_versions(&[id]).await.expect_err("too few");
        assert!(matches!(err, ServiceError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn remove_alternate_sources_clears_the_group() {
        let db = test_db().await;
        let primary = Uuid::from_u128(0x311);
        let alt = Uuid::from_u128(0x312);
        seed_item(&db, primary, BaseItemKind::Movie).await;
        seed_item(&db, alt, BaseItemKind::Movie).await;
        set_width(&db, primary, 1920).await;
        set_width(&db, alt, 640).await;
        let mgr = manager(&db);
        mgr.merge_versions(&[primary, alt]).await.expect("merge");

        // Splitting from the *alternate* still clears the whole group.
        mgr.remove_alternate_sources(alt).await.expect("remove");

        assert_eq!(
            mgr.get_item_by_id(primary)
                .await
                .expect("read")
                .expect("some")
                .primary_version_id,
            None
        );
        assert_eq!(
            mgr.get_item_by_id(alt)
                .await
                .expect("read")
                .expect("some")
                .primary_version_id,
            None
        );
    }

    /// The `item ??= new Genre()` stand-in: an all-default row whose id is
    /// `Guid.Empty` and whose only meaningful column is the `Type`, so the DTO
    /// the controller serializes says `"Type": "Genre"` and nothing else.
    #[tokio::test]
    async fn the_empty_by_name_item_carries_only_its_kind() {
        let db = test_db().await;
        let mgr = manager(&db);
        let empty = mgr.empty_by_name_item(BaseItemKind::MusicGenre);
        assert_eq!(empty.id, ferrofin_db::store::guid_to_db(Uuid::nil()));
        assert_eq!(
            empty.type_,
            crate::item_type_lookup::stored_type_name(BaseItemKind::MusicGenre).expect("known")
        );
        assert!(empty.name.is_none());
        assert!(empty.path.is_none());
        assert!(empty.sort_name.is_none());
    }

    /// `find_named_item` resolves an existing by-name row and, unlike
    /// `get_named_item`, creates nothing when there is none — the split C#
    /// makes between `GetGenre` (`CreateItemByName`) and the slug branch's
    /// plain `GetItemList` lookups.
    #[tokio::test]
    async fn find_named_item_resolves_without_creating() {
        let db = test_db().await;
        let mgr = manager(&db);
        let genre = Uuid::from_u128(0xE01);
        crate::test_support::seed_named_item(&db, genre, BaseItemKind::Genre, "R&B").await;
        crate::test_support::set_clean_name(&db, genre, "R&B").await;

        let found = mgr
            .find_named_item(BaseItemKind::Genre, "R&B")
            .await
            .expect("lookup");
        assert_eq!(
            found.map(|e| e.id),
            Some(ferrofin_db::store::guid_to_db(genre))
        );

        assert!(
            mgr.find_named_item(BaseItemKind::Genre, "No Such Genre")
                .await
                .expect("lookup")
                .is_none()
        );
        let all_genres = mgr
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Genre],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("genre rows");
        assert_eq!(all_genres.len(), 1, "the miss must not have minted a row");
    }

    #[tokio::test]
    async fn remove_alternate_sources_missing_item_is_not_found() {
        let db = test_db().await;
        let mgr = manager(&db);
        let err = mgr
            .remove_alternate_sources(Uuid::from_u128(0x3FF))
            .await
            .expect_err("missing");
        assert!(matches!(err, ServiceError::NotFound(_)));
    }

    struct CultureScanRunner {
        captured: Mutex<Vec<String>>,
        started: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl ScanRunner for CultureScanRunner {
        async fn run(
            &self,
            _: &ScanTarget,
            _: ScanRun<'_>,
        ) -> Result<crate::library_scan::ScanOutcome, ServiceError> {
            self.captured
                .lock()
                .unwrap()
                .push(ferrofin_util::current_culture::capture());
            self.started.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            self.captured
                .lock()
                .unwrap()
                .push(ferrofin_util::current_culture::capture());
            Ok(crate::library_scan::ScanOutcome::default())
        }
    }

    #[tokio::test]
    async fn refresh_queue_and_child_scans_inherit_the_starting_callers_culture() {
        let db = test_db().await;
        let runner = Arc::new(CultureScanRunner {
            captured: Mutex::new(Vec::new()),
            started: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        let mgr = manager(&db).with_scan_runner(runner.clone());
        ferrofin_util::current_culture::scope("sv".into(), mgr.queue_library_scan())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), runner.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        ferrofin_util::current_culture::scope("de-DE".into(), async {
            mgr.submit(
                ScanRequest::folder_refresh(
                    ScanTarget::Library(Uuid::from_u128(0xC0)),
                    replace_all(),
                ),
                false,
                None,
            );
        })
        .await;
        until_queued(&mgr, 1, 0).await;
        runner.release.add_permits(1);
        tokio::time::timeout(std::time::Duration::from_secs(2), runner.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        runner.release.add_permits(1);
        until_idle(&mgr).await;
        assert_eq!(
            *runner.captured.lock().unwrap(),
            ["sv", "sv", "sv", "sv"],
            "one source Task.Run drains all queued requests under its starting culture"
        );
        ferrofin_util::current_culture::scope("en-US".into(), mgr.queue_library_scan())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), runner.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        runner.release.add_permits(1);
        until_idle(&mgr).await;
        assert_eq!(
            &runner.captured.lock().unwrap()[4..],
            ["en-US", "en-US"],
            "a new worker captures a new caller"
        );
    }
    #[derive(Default)]
    struct CollapsingConfiguration(
        std::sync::Mutex<ferrofin_model::configuration::ServerConfiguration>,
    );
    #[async_trait]
    impl ferrofin_traits::configuration::ServerConfigurationManager for CollapsingConfiguration {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("not needed")
        }
        async fn configuration(
            &self,
        ) -> Result<Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError> {
            Ok(Arc::new(self.0.lock().unwrap().clone()))
        }
        async fn update_configuration(
            &self,
            value: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            *self.0.lock().unwrap() = value.clone();
            Ok(())
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            Ok(ferrofin_model::branding::BrandingOptions::default())
        }
        async fn update_branding(
            &self,
            _: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// One episode row of [`long_season_episodes`]: its name (also its
    /// `SortName` order), season and episode numbers, premiere day and
    /// `Data` blob.
    type LongSeasonRow = (
        String,
        i64,
        Option<i64>,
        Option<i64>,
        Option<serde_json::Value>,
    );

    /// Saves a series with seasons 0 and 2 and `episodes` (all in season 2's
    /// presentation, specials in season 0), then lists season 2 through
    /// `season_episode_rows` (the season listing's and the scan's sort) and
    /// returns the names in the order it gave.
    async fn long_season_episodes(
        episodes: Vec<LongSeasonRow>,
        include_specials: bool,
    ) -> Vec<String> {
        let db = test_db().await;
        let library = manager(&db);
        let series = Uuid::new_v4();
        let key = "long-series";
        let season = |id: Uuid, number: i64| BaseItemEntity {
            id: guid_to_db(id),
            type_: "MediaBrowser.Controller.Entities.TV.Season".into(),
            name: Some(format!("Season {number}")),
            index_number: Some(number),
            parent_id: Some(guid_to_db(series)),
            series_id: Some(guid_to_db(series)),
            series_presentation_unique_key: Some(key.into()),
            presentation_unique_key: Some(format!("long-season-{number}")),
            is_folder: true,
            ..Default::default()
        };
        let (specials, two) = (Uuid::new_v4(), Uuid::new_v4());
        let mut rows = vec![
            BaseItemEntity {
                id: guid_to_db(series),
                type_: "MediaBrowser.Controller.Entities.TV.Series".into(),
                name: Some("Long show".into()),
                is_folder: true,
                presentation_unique_key: Some(key.into()),
                ..Default::default()
            },
            season(specials, 0),
            season(two, 2),
        ];
        for (name, season_number, index, day, data) in episodes {
            let season_id = if season_number == 0 { specials } else { two };
            rows.push(BaseItemEntity {
                id: guid_to_db(Uuid::new_v4()),
                type_: "MediaBrowser.Controller.Entities.TV.Episode".into(),
                sort_name: Some(name.to_lowercase()),
                name: Some(name),
                parent_id: Some(guid_to_db(season_id)),
                season_id: Some(guid_to_db(season_id)),
                series_id: Some(guid_to_db(series)),
                series_presentation_unique_key: Some(key.into()),
                parent_index_number: Some(season_number),
                index_number: index,
                premiere_date: day.map(|day| {
                    chrono::DateTime::from_timestamp(1_600_000_000 + day * 86_400, 0).unwrap()
                }),
                data: data.map(|data| data.to_string()),
                ..Default::default()
            });
        }
        library.persistence.save_items(&rows).await.unwrap();
        let season_row = library.items.retrieve_item(two).await.unwrap().unwrap();
        season_episode_rows(
            library.items.as_ref(),
            two,
            season_row,
            &InternalItemsQuery::default(),
            include_specials,
        )
        .await
        .unwrap()
        .into_iter()
        .filter_map(|row| row.name)
        .collect()
    }

    /// The season listing answers an error when its series cannot be read;
    /// only the scan counts such a series as none (gl-1748).
    #[tokio::test]
    async fn season_episode_rows_fails_when_the_series_cannot_be_read() {
        let db = test_db().await;
        let library = manager(&db);
        let (series, season) = (Uuid::new_v4(), Uuid::new_v4());
        library
            .persistence
            .save_items(&[
                BaseItemEntity {
                    id: guid_to_db(series),
                    type_: "MediaBrowser.Controller.Entities.TV.Series".into(),
                    is_folder: true,
                    ..Default::default()
                },
                BaseItemEntity {
                    id: guid_to_db(season),
                    type_: "MediaBrowser.Controller.Entities.TV.Season".into(),
                    index_number: Some(1),
                    parent_id: Some(guid_to_db(series)),
                    series_id: Some(guid_to_db(series)),
                    is_folder: true,
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        let season_row = library.items.retrieve_item(season).await.unwrap().unwrap();
        db.close().await;

        let listed = season_episode_rows(
            library.items.as_ref(),
            season,
            season_row,
            &InternalItemsQuery::default(),
            true,
        )
        .await;

        assert!(listed.is_err(), "{listed:?}");
    }

    /// gl-905, the undated shape: 22 unnumbered season-2 episodes in
    /// `SortName` order, premiered on days 20 to 11, then one undated, then
    /// days 10 to 0. The aired-order comparer calls the undated row equal to
    /// two rows it orders apart, which `slice::sort_by` panicked on.
    #[tokio::test]
    async fn a_season_with_an_undated_episode_among_dated_ones_lists_them_by_date() {
        let days = (11..=20)
            .rev()
            .map(Some)
            .chain([None])
            .chain((0..=10).rev().map(Some));
        let rows = days
            .enumerate()
            .map(|(row, day)| {
                let name = day.map_or_else(
                    || format!("Row {row:02} undated"),
                    |day| format!("Row {row:02} day {day:02}"),
                );
                (name, 2, None, day, None)
            })
            .collect();
        let names = long_season_episodes(rows, false).await;
        assert_eq!(names.len(), 22);
        let dated: Vec<_> = names
            .iter()
            .filter(|name| !name.ends_with("undated"))
            .collect();
        let mut by_day = dated.clone();
        by_day.sort_by_key(|name| name.rsplit(' ').next().map(str::to_owned));
        assert_eq!(dated, by_day, "the dated episodes keep their date order");
    }

    /// gl-905, the positioned-special shape: a special that airs before
    /// episode 20 of season 2, an unnumbered undated season-2 episode, then
    /// episodes 20 down to 1, in that `SortName` order. The unnumbered row
    /// comes before episode 1, episode 1 before the special, yet the comparer
    /// calls the unnumbered row equal to the special ("Can't really compare").
    #[tokio::test]
    async fn a_season_with_a_special_and_an_unnumbered_episode_keeps_the_episode_order() {
        let mut rows: Vec<LongSeasonRow> = vec![
            (
                "Row 00 special".into(),
                0,
                Some(1),
                None,
                Some(serde_json::json!({
                    "AirsBeforeSeasonNumber": 2,
                    "AirsBeforeEpisodeNumber": 20,
                })),
            ),
            ("Row 01 unnumbered".into(), 2, None, None, None),
        ];
        rows.extend((1..=20).rev().enumerate().map(|(row, episode)| {
            (
                format!("Row {:02} episode {episode:02}", row + 2),
                2,
                Some(episode),
                None,
                None,
            )
        }));
        let names = long_season_episodes(rows, true).await;
        assert_eq!(names.len(), 22);
        let episodes: Vec<_> = names
            .iter()
            .filter(|name| name.contains("episode"))
            .collect();
        let mut numbered = episodes.clone();
        numbered.sort_by_key(|name| name.rsplit(' ').next().map(str::to_owned));
        assert_eq!(episodes, numbered, "the numbered episodes keep their order");
        let at = |suffix: &str| names.iter().position(|name| name.ends_with(suffix));
        assert!(at("special") < at("episode 20"), "{names:?}");
        assert!(at("special") > at("episode 19"), "{names:?}");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn season_display_specials_is_live_and_precedes_filter_sort_count_and_page() {
        use ferrofin_model::{dto::SortOrder, live_tv::ItemSortBy};
        let tmp = tempfile::tempdir().unwrap();
        let db = test_db().await;
        let config = Arc::new(CollapsingConfiguration::default());
        let library = manager(&db).with_dashboard_configuration(config.clone());
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::new_v4()).await;
        let series = Uuid::new_v4();
        let zero = Uuid::new_v4();
        let one = Uuid::new_v4();
        let key = "display-series";
        let mut rows = vec![BaseItemEntity {
            id: guid_to_db(series),
            type_: "MediaBrowser.Controller.Entities.TV.Series".into(),
            name: Some("Display show".into()),
            is_folder: true,
            presentation_unique_key: Some(key.into()),
            path: Some(tmp.path().join("show").to_string_lossy().into_owned()),
            ..Default::default()
        }];
        for (id, number) in [(zero, 0), (one, 1)] {
            rows.push(BaseItemEntity {
                id: guid_to_db(id),
                type_: "MediaBrowser.Controller.Entities.TV.Season".into(),
                name: Some(format!("Season {number}")),
                sort_name: Some(format!("{number:04}")),
                index_number: Some(number),
                parent_id: Some(guid_to_db(series)),
                // Guid.Empty must use the real Series parent.
                series_id: Some(guid_to_db(Uuid::nil())),
                series_presentation_unique_key: Some(key.into()),
                presentation_unique_key: Some(format!("display-season-{number}")),
                is_folder: true,
                path: Some(
                    tmp.path()
                        .join(format!("show/season{number}"))
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            });
        }
        // Duplicate season numbers can exist in grouped/adopted series. The
        // direct Series child's fallback must use the first saved season order,
        // not the iteration order of the identity lookup map.
        rows.push(BaseItemEntity {
            id: guid_to_db(Uuid::new_v4()),
            type_: "MediaBrowser.Controller.Entities.TV.Season".into(),
            name: Some("Replica season 1".into()),
            sort_name: Some("9999".into()),
            index_number: Some(1),
            parent_id: Some(guid_to_db(series)),
            series_id: Some(guid_to_db(series)),
            series_presentation_unique_key: Some(key.into()),
            presentation_unique_key: Some("other-season-key".into()),
            is_folder: true,
            path: Some(tmp.path().join("replica").to_string_lossy().into_owned()),
            ..Default::default()
        });
        let mut episode_ids = Vec::new();
        for (season_id, number, index, name, physical) in [
            (one, 1, 1, "One", true),
            (one, 1, 2, "Two", true),
            (zero, 0, 1, "Z Special", true),
            (one, 1, 3, "Missing", false),
        ] {
            let id = Uuid::new_v4();
            episode_ids.push(id);
            rows.push(BaseItemEntity {
                id: guid_to_db(id),
                type_: "MediaBrowser.Controller.Entities.TV.Episode".into(),
                name: Some(name.into()),
                sort_name: Some(name.to_lowercase()),
                clean_name: Some(name.to_lowercase()),
                parent_id: Some(guid_to_db(if name == "One" { series } else { season_id })),
                // A direct Series child resolves its season by its number.
                season_id: Some(guid_to_db(if name == "One" {
                    Uuid::nil()
                } else {
                    season_id
                })),
                parent_index_number: Some(number),
                index_number: Some(index),
                series_id: Some(guid_to_db(series)),
                series_presentation_unique_key: Some(key.into()),
                media_type: Some("Video".into()),
                is_virtual_item: !physical,
                path: physical.then(|| {
                    tmp.path()
                        .join(format!("{name}.mkv"))
                        .to_string_lossy()
                        .into_owned()
                }),
                data: (number == 0).then(|| {
                    serde_json::json!({"AirsBeforeSeasonNumber":1,"AirsBeforeEpisodeNumber":2})
                        .to_string()
                }),
                ..Default::default()
            });
        }
        library.persistence.save_items(&rows).await.unwrap();
        let query = InternalItemsQuery {
            user: Some(Arc::new(user)),
            parent_id: one,
            parent_type: Some(BaseItemKind::Season),
            apply_folder_display_options: true,
            ..Default::default()
        };
        let names = |result: QueryResult<BaseItemEntity>| {
            result
                .items
                .into_iter()
                .map(|row| row.name.unwrap())
                .collect::<Vec<_>>()
        };
        for enabled in [false, true, false] {
            config.0.lock().unwrap().display_specials_within_seasons = enabled;
            let expected = if enabled {
                vec!["One", "Z Special", "Two", "Missing"]
            } else {
                vec!["One", "Two", "Missing"]
            };
            for recursive in [false, true] {
                let selected = InternalItemsQuery {
                    recursive,
                    ..query.clone()
                };
                let result = library.query_items(&selected).await.unwrap();
                assert_eq!(
                    result.total_record_count,
                    i32::try_from(expected.len()).unwrap()
                );
                assert_eq!(names(result), expected);
                let page = library
                    .query_items(&InternalItemsQuery {
                        start_index: Some(1),
                        limit: Some(1),
                        ..selected.clone()
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    page.total_record_count,
                    i32::try_from(expected.len()).unwrap()
                );
                assert_eq!(names(page), [if enabled { "Z Special" } else { "Two" }]);
            }
            let physical = library
                .query_items(&InternalItemsQuery {
                    is_virtual_item: Some(false),
                    ..query.clone()
                })
                .await
                .unwrap();
            assert_eq!(
                names(physical),
                if enabled {
                    vec!["One", "Z Special", "Two"]
                } else {
                    vec!["One", "Two"]
                }
            );
            let prefix = library
                .query_items(&InternalItemsQuery {
                    name_starts_with: Some("Z".into()),
                    ..query.clone()
                })
                .await
                .unwrap();
            assert_eq!(
                names(prefix),
                if enabled { vec!["Z Special"] } else { vec![] }
            );
            let sorted = library
                .query_items(&InternalItemsQuery {
                    order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
                    ..query.clone()
                })
                .await
                .unwrap();
            assert_eq!(
                names(sorted),
                if enabled {
                    vec!["Missing", "One", "Two", "Z Special"]
                } else {
                    vec!["Missing", "One", "Two"]
                }
            );
            let descending = library
                .query_items(&InternalItemsQuery {
                    order_by: vec![(ItemSortBy::AiredEpisodeOrder, SortOrder::Descending)],
                    ..query.clone()
                })
                .await
                .unwrap();
            assert_eq!(
                names(descending),
                if enabled {
                    vec!["Missing", "Two", "Z Special", "One"]
                } else {
                    vec!["Missing", "Two", "One"]
                }
            );
            let adjacent = library
                .query_items(&InternalItemsQuery {
                    adjacent_to: Some(episode_ids[1]),
                    start_index: Some(1),
                    limit: Some(1),
                    ..query.clone()
                })
                .await
                .unwrap();
            assert_eq!(adjacent.total_record_count, 3);
            assert_eq!(names(adjacent), ["Two"]);
            let zero_result = library
                .query_items(&InternalItemsQuery {
                    parent_id: zero,
                    ..query.clone()
                })
                .await
                .unwrap();
            assert_eq!(names(zero_result), ["Z Special"]);
            let orphan = Uuid::new_v4();
            let orphan_result = library
                .query_items(&InternalItemsQuery {
                    parent_id: orphan,
                    ..query.clone()
                })
                .await
                .unwrap();
            assert!(orphan_result.items.is_empty(), "{:?}", orphan_result.items);
            for recursive in [false, true] {
                let direct = library
                    .query_items(&InternalItemsQuery {
                        item_ids: vec![episode_ids[2]],
                        recursive,
                        ..query.clone()
                    })
                    .await
                    .unwrap();
                assert!(
                    direct.items.is_empty(),
                    "internal explicit IDs keep the supplied parent and bypass aired selection"
                );
            }
        }
    }

    #[test]
    fn collection_display_guard_matches_the_pinned_allow_list_and_parent_exclusions() {
        let mut query = InternalItemsQuery {
            collapse_box_set_items: Some(true),
            ..Default::default()
        };
        assert!(super::folder_should_collapse(&query, false, false));
        macro_rules! boolean_guard { ($($field:ident),*) => { $(
            query.$field = Some(false);
            assert!(!super::folder_allows_collapsing(&query), stringify!($field));
            query.$field = None;
        )* }; }
        boolean_guard!(
            is_favorite,
            is_favorite_or_liked,
            is_liked,
            is_played,
            is_resumable,
            is_folder,
            has_imdb_id,
            has_official_rating,
            has_overview,
            has_parental_rating,
            has_special_feature,
            has_subtitles,
            has_theme_song,
            has_theme_video,
            has_tmdb_id,
            has_trailer,
            is_3d,
            is_4k,
            is_hd,
            is_locked,
            is_place_holder
        );
        macro_rules! list_guard { ($($field:ident => $value:expr),*) => { $(
            query.$field.push($value);
            assert!(!super::folder_allows_collapsing(&query), stringify!($field));
            query.$field.clear();
        )* }; }
        list_guard!(genres => "Drama".into(), genre_ids => Uuid::new_v4(), image_types => ImageType::Primary,
            person_ids => Uuid::new_v4(), item_ids => Uuid::new_v4(), studio_ids => Uuid::new_v4(),
            video_types => ferrofin_model::entities::VideoType::VideoFile, years => 2020,
            tags => "tag".into(), official_ratings => "PG".into());
        query.person = Some("Person".into());
        assert!(!super::folder_allows_collapsing(&query));
        query.person = Some(" ".into());
        query.min_index_number = Some(1);
        assert!(!super::folder_allows_collapsing(&query));
        query.min_index_number = None;
        for order in [
            ferrofin_model::live_tv::ItemSortBy::CommunityRating,
            ferrofin_model::live_tv::ItemSortBy::CriticRating,
            ferrofin_model::live_tv::ItemSortBy::Runtime,
        ] {
            query.order_by = vec![(order, ferrofin_model::dto::SortOrder::Ascending)];
            assert!(!super::folder_allows_collapsing(&query));
        }
        query.order_by.clear();
        // These are deliberately not part of AllowBoxSetCollapsing.
        query.has_tvdb_id = Some(false);
        query.min_community_rating = Some(1.0);
        query.min_width = Some(1);
        assert!(super::folder_allows_collapsing(&query));
        for parent in [
            BaseItemKind::BoxSet,
            BaseItemKind::Season,
            BaseItemKind::MusicAlbum,
            BaseItemKind::MusicArtist,
        ] {
            query.parent_type = Some(parent);
            assert!(!super::folder_should_collapse(&query, true, true));
        }
    }

    #[test]
    fn post_collapse_name_ranges_use_ordinal_comparison_and_literal_prefixes() {
        let row = BaseItemEntity {
            sort_name: Some("𐀀 title".into()),
            ..Default::default()
        };
        assert!(
            !super::folder_name_matches(
                &row,
                &InternalItemsQuery {
                    name_less_than: Some("\u{e000}".into()),
                    ..Default::default()
                }
            ),
            "pinned Linux .NET OrdinalIgnoreCase orders the supplementary scalar after the BMP private-use codepoint"
        );
        let row = BaseItemEntity {
            sort_name: Some("alpha% title".into()),
            ..Default::default()
        };
        assert!(!super::folder_name_matches(
            &row,
            &InternalItemsQuery {
                name_starts_with: Some("Alpha_".into()),
                ..Default::default()
            }
        ));
        assert!(super::folder_name_matches(
            &row,
            &InternalItemsQuery {
                name_starts_with: Some("Alpha%".into()),
                ..Default::default()
            }
        ));
        // The long s keeps its case: `ToUpperInvariant` maps it to `S`, ordinal casing does not.
        let row = BaseItemEntity {
            sort_name: Some("ſtar".into()),
            ..Default::default()
        };
        assert!(!super::folder_name_matches(
            &row,
            &InternalItemsQuery {
                name_starts_with: Some("S".into()),
                ..Default::default()
            }
        ));
    }

    /// `Folder.QueryRecursive` post-filters a user's playlist-only listing
    /// through `Playlist.IsVisible` (v12.2 Folder.cs:1008-1062): owner, share
    /// member or open access, and no administrator exception: Jellyfin 12.2
    /// counts only the open playlists for an administrator who owns and
    /// shares none (`Recursive=true&IncludeItemTypes=Playlist&Limit=0`, issue
    /// #53).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one fixture, three readers, then paging
    async fn a_recursive_playlist_listing_shows_only_playlists_the_user_may_open() {
        use crate::user_entity_ext::set_permission;
        use ferrofin_db::enums::PermissionKind;
        use ferrofin_model::{dto::SortOrder, live_tv::ItemSortBy};
        let db = test_db().await;
        let data = tempfile::tempdir().unwrap();
        let base = manager(&db);
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            Arc::new(crate::LocalizationManager::new("US")),
            data.path().to_string_lossy().into_owned(),
        ));
        let library = base
            .with_dashboard_configuration(Arc::new(CollapsingConfiguration::default()))
            .with_visibility(visibility);
        let folder = Uuid::new_v4();
        seed_named_item(&db, folder, BaseItemKind::PlaylistsFolder, "Playlists").await;
        let [owner, member, admin] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let mut users = Vec::new();
        for (id, name) in [(owner, "owner"), (member, "member"), (admin, "admin")] {
            users.push(crate::test_support::seed_named_user(&db, id, name).await);
            crate::test_support::grant_default_permissions(&db, id).await;
        }
        set_permission(&db, &users[2].id, PermissionKind::IsAdministrator, true)
            .await
            .expect("admin");
        let share = serde_json::json!([{"UserId": member, "CanEdit": false}]);
        for (name, shares, open) in [
            ("Private", serde_json::json!([]), false),
            ("Shared", share, false),
            ("Open", serde_json::json!([]), true),
        ] {
            let id = Uuid::new_v4();
            crate::test_support::seed_child_item(&db, id, BaseItemKind::Playlist, name, folder)
                .await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.top_parent_id.clone_from(&row.parent_id);
            row.path = Some(
                data.path()
                    .join("playlists")
                    .join(name)
                    .display()
                    .to_string(),
            );
            row.data = Some(
                serde_json::json!({"OwnerUserId": owner, "OpenAccess": open, "Shares": shares})
                    .to_string(),
            );
            crate::test_support::save_item(&db, &row).await;
        }
        let listing = |user: &ferrofin_db::entities::users::UserEntity, limit| InternalItemsQuery {
            user: Some(Arc::new(user.clone())),
            recursive: true,
            include_item_types: vec![BaseItemKind::Playlist],
            apply_folder_display_options: true,
            limit,
            ..Default::default()
        };
        let names = |result: QueryResult<BaseItemEntity>| {
            let mut names: Vec<_> = result.items.into_iter().filter_map(|i| i.name).collect();
            names.sort();
            names
        };

        let probe = library
            .query_items(&listing(&users[2], Some(0)))
            .await
            .expect("admin count");
        assert_eq!((probe.total_record_count, probe.items.len()), (1, 0));
        for (user, expected) in [
            (&users[0], vec!["Open", "Private", "Shared"]),
            (&users[1], vec!["Open", "Shared"]),
            (&users[2], vec!["Open"]),
        ] {
            let result = library
                .query_items(&listing(user, None))
                .await
                .expect("listing");
            assert_eq!(
                result.total_record_count,
                i32::try_from(expected.len()).unwrap()
            );
            assert_eq!(names(result), expected);
        }
        let page = library
            .query_items(&InternalItemsQuery {
                start_index: Some(1),
                ..listing(&users[0], Some(1))
            })
            .await
            .expect("page");
        assert_eq!(
            (page.start_index, page.total_record_count, page.items.len()),
            (1, 3, 1)
        );
        let uncounted = library
            .query_items(&InternalItemsQuery {
                enable_total_record_count: false,
                ..listing(&users[0], None)
            })
            .await
            .expect("uncounted");
        assert_eq!(
            (uncounted.total_record_count, uncounted.items.len()),
            (0, 3),
            "QueryWithPostFiltering reports 0 when no total was asked for"
        );
        // `AdjacentTo` reaches `GetItemList` with the query, so the SQL result
        // is trimmed to the item and its neighbours BEFORE the visibility
        // filter: by name the window around "Open" is Open and Private, which
        // the member cannot open, so their "Shared" is not in it.
        let by_name = vec![(ItemSortBy::SortName, SortOrder::Ascending)];
        let open = library
            .query_items(&InternalItemsQuery {
                order_by: by_name.clone(),
                ..listing(&users[0], None)
            })
            .await
            .expect("listing")
            .items
            .into_iter()
            .find(|item| item.name.as_deref() == Some("Open"))
            .and_then(|item| Uuid::parse_str(&item.id).ok())
            .expect("open playlist");
        for (user, expected) in [
            (&users[0], vec!["Open", "Private"]),
            (&users[1], vec!["Open"]),
        ] {
            let around = library
                .query_items(&InternalItemsQuery {
                    adjacent_to: Some(open),
                    order_by: by_name.clone(),
                    ..listing(user, None)
                })
                .await
                .expect("adjacent listing");
            assert_eq!(names(around), expected);
        }
    }

    /// The same post-filter applies to a box-set-only listing (the Collections
    /// tab): `BoxSet.IsVisibleStandalone` hides a set whose members all sit in
    /// libraries the user cannot open, and keeps an empty one.
    #[tokio::test]
    async fn a_recursive_box_set_listing_hides_sets_from_blocked_libraries() {
        use crate::test_support::seed_child_item;
        use ferrofin_traits::persistence::LinkedChildrenService as _;
        let db = test_db().await;
        let data = tempfile::tempdir().unwrap();
        let base = manager(&db);
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            Arc::new(crate::LocalizationManager::new("US")),
            data.path().to_string_lossy().into_owned(),
        ));
        let library = base
            .with_dashboard_configuration(Arc::new(CollapsingConfiguration::default()))
            .with_visibility(visibility);
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::new_v4()).await;
        let [shown_library, blocked_library, collections] =
            [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        for (id, name) in [
            (shown_library, "Shown"),
            (blocked_library, "Blocked"),
            (collections, "Collections"),
        ] {
            seed_named_item(&db, id, BaseItemKind::CollectionFolder, name).await;
        }
        let links = crate::linked_children_service::FerrofinLinkedChildrenService::new(db.clone());
        for (name, member_library) in [
            ("Hidden set", Some(blocked_library)),
            ("Shown set", Some(shown_library)),
            ("Empty set", None),
        ] {
            let set = Uuid::new_v4();
            seed_child_item(&db, set, BaseItemKind::BoxSet, name, collections).await;
            let mut row = crate::test_support::fetch_item(&db, set).await;
            row.top_parent_id.clone_from(&row.parent_id);
            crate::test_support::save_item(&db, &row).await;
            if let Some(member_library) = member_library {
                let movie = Uuid::new_v4();
                seed_child_item(&db, movie, BaseItemKind::Movie, name, member_library).await;
                links
                    .upsert_linked_child(set, movie, 0)
                    .await
                    .expect("link");
            }
        }
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            ferrofin_db::enums::PreferenceKind::BlockedMediaFolders,
            &[ferrofin_db::store::guid_to_db(blocked_library)],
        )
        .await
        .expect("block");

        let result = library
            .query_items(&InternalItemsQuery {
                user: Some(Arc::new(user)),
                recursive: true,
                include_item_types: vec![BaseItemKind::BoxSet],
                apply_folder_display_options: true,
                ..Default::default()
            })
            .await
            .expect("listing");
        let mut names: Vec<_> = result.items.into_iter().filter_map(|i| i.name).collect();
        names.sort();
        assert_eq!(result.total_record_count, 2);
        assert_eq!(names, ["Empty set", "Shown set"]);
    }

    /// gl-571: a box set's own listing keeps only the members in libraries
    /// the user can open — `Folder.GetLinkedChildren(User)` with
    /// `BoxSet.FilterLinkedChildrenPerUser` (v12.2 `Folder.cs:1736-1793`) —
    /// in the listing and its count.
    #[tokio::test]
    async fn a_box_set_lists_only_members_from_libraries_the_user_can_open() {
        let db = test_db().await;
        let fixture = crate::test_support::seed_box_set_across_libraries(&db).await;
        let library = crate::test_support::rooted_library_manager(
            &db,
            fixture.roots,
            Arc::new(CollapsingConfiguration::default()),
        );
        let result = library
            .query_items(&InternalItemsQuery {
                user: Some(Arc::new(fixture.user)),
                parent_id: fixture.set,
                parent_type: Some(BaseItemKind::BoxSet),
                apply_folder_display_options: true,
                enable_total_record_count: true,
                ..Default::default()
            })
            .await
            .expect("listing");
        let names: Vec<_> = result.items.into_iter().filter_map(|i| i.name).collect();
        assert_eq!(names, ["Shown"]);
        assert_eq!(result.total_record_count, 1);
    }

    /// `BoxSet.GetChildren` sorts the set's direct members by its
    /// `DisplayOrder` (default `PremiereDate`; `Default` keeps the order the
    /// members were added in; an unparseable one is `PremiereDate`) unless the
    /// request orders them itself — read off a Jellyfin 12.2 oracle on a set
    /// created from Zeta (2001), Alpha (2003), Mid (1999), Beta (2002). Its own
    /// listing totals every member even with the count off.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one set, every display order
    async fn a_box_set_lists_its_members_by_its_display_order() {
        use ferrofin_model::{dto::SortOrder, live_tv::ItemSortBy};
        use ferrofin_traits::collections::{CollectionCreationOptions, CollectionManager};
        let db = test_db().await;
        let temporary_paths = tempfile::tempdir().unwrap();
        let base = manager(&db);
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            Arc::new(crate::LocalizationManager::new("US")),
            temporary_paths.path().to_string_lossy().into_owned(),
        ));
        let library = Arc::new(
            base.with_dashboard_configuration(Arc::new(CollapsingConfiguration::default()))
                .with_visibility(visibility),
        );
        let folder = Uuid::new_v4();
        seed_named_item(&db, folder, BaseItemKind::CollectionFolder, "Library").await;
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::new_v4()).await;
        let paths: Arc<dyn ferrofin_traits::system::ServerApplicationPaths> = {
            let temp = temporary_paths.path();
            Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
                temp.to_str().unwrap(),
                temp.join("log").to_str().unwrap(),
                temp.join("config").to_str().unwrap(),
                temp.join("cache").to_str().unwrap(),
                temp.join("web").to_str().unwrap(),
            ))
        };
        let collections: Arc<dyn CollectionManager> =
            Arc::new(crate::collection_manager::FerrofinCollectionManager::new(
                db.clone(),
                library.clone(),
                Arc::new(
                    crate::linked_children_service::FerrofinLinkedChildrenService::new(db.clone()),
                ),
                paths,
            ));
        library.attach_collections(&collections);
        let mut members = Vec::new();
        for (name, year) in [
            ("Zeta", 2001),
            ("Alpha", 2003),
            ("Mid", 1999),
            ("Beta", 2002),
        ] {
            let id = Uuid::new_v4();
            seed_named_item(&db, id, BaseItemKind::Movie, name).await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.parent_id = Some(guid_to_db(folder));
            row.top_parent_id = Some(guid_to_db(folder));
            row.sort_name = Some(name.to_lowercase());
            row.clean_name = Some(crate::text_util::get_clean_value(name));
            row.premiere_date = chrono::NaiveDate::from_ymd_opt(year, 6, 1)
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| date.and_utc());
            row.production_year = Some(i64::from(year));
            library.persistence.save_items(&[row]).await.unwrap();
            members.push(id);
        }
        let set = collections
            .create_collection(&CollectionCreationOptions {
                name: "Box".into(),
                item_id_list: members.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        let set_id = Uuid::parse_str(&set.id).unwrap();
        let names = |result: QueryResult<BaseItemEntity>| {
            result
                .items
                .into_iter()
                .map(|item| item.name.unwrap())
                .collect::<Vec<_>>()
        };
        let list = |recursive: bool, order: Vec<(ItemSortBy, SortOrder)>| {
            let query = InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                parent_id: set_id,
                parent_type: Some(BaseItemKind::BoxSet),
                recursive,
                apply_folder_display_options: true,
                order_by: order,
                ..Default::default()
            };
            let library = Arc::clone(&library);
            async move { names(library.query_items(&query).await.unwrap()) }
        };
        let set_display_order = |value: Option<&'static str>| {
            let db = db.clone();
            async move {
                let mut row = crate::test_support::fetch_item(&db, set_id).await;
                let mut data = crate::item_data::parse_data(row.data.as_deref());
                match value {
                    Some(value) => data.insert("DisplayOrder".to_owned(), value.into()),
                    None => data.remove("DisplayOrder"),
                };
                row.data = Some(serde_json::Value::Object(data).to_string());
                crate::test_support::save_item(&db, &row).await;
            }
        };

        // Nothing stored: the constructor's `PremiereDate`.
        set_display_order(None).await;
        let by_date = ["Mid", "Zeta", "Beta", "Alpha"];
        assert_eq!(list(false, vec![]).await, by_date);
        let by_name = ["Alpha", "Beta", "Mid", "Zeta"];
        assert_eq!(
            list(true, vec![]).await,
            by_name,
            "a recursive listing is the repository query, which ignores the set's order"
        );
        // An order the request names wins.
        assert_eq!(
            list(false, vec![(ItemSortBy::SortName, SortOrder::Ascending)]).await,
            ["Alpha", "Beta", "Mid", "Zeta"]
        );
        // The set's own: a name, a number, an unparseable text.
        set_display_order(Some("SortName")).await;
        assert_eq!(list(false, vec![]).await, ["Alpha", "Beta", "Mid", "Zeta"]);
        set_display_order(Some("10")).await;
        assert_eq!(list(false, vec![]).await, ["Alpha", "Beta", "Mid", "Zeta"]);
        for unparseable in ["premieredate", "", "Nonsense"] {
            set_display_order(Some(unparseable)).await;
            assert_eq!(list(false, vec![]).await, by_date, "{unparseable:?}");
        }
        // `Default`: the order the members were added in.
        set_display_order(Some("Default")).await;
        let added = ["Zeta", "Alpha", "Mid", "Beta"];
        assert_eq!(list(false, vec![]).await, added);
        assert_eq!(list(true, vec![]).await, by_name);
        // `AdjacentTo` follows the set's own order: by the order added, Alpha
        // sits between Zeta and Mid, and Beta falls outside its window.
        let around = library
            .query_items(&InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                parent_id: set_id,
                parent_type: Some(BaseItemKind::BoxSet),
                apply_folder_display_options: true,
                adjacent_to: Some(members[1]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(names(around), ["Zeta", "Alpha", "Mid"]);
        // With the count off, the set's own listing still totals every member
        // (`PostFilterAndSort` → `SortAndPage` counts before it pages), and a
        // recursive one, the repository's `GetItemList`, totals its page.
        let uncounted = |recursive: bool| {
            let query = InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                parent_id: set_id,
                parent_type: Some(BaseItemKind::BoxSet),
                recursive,
                apply_folder_display_options: true,
                start_index: Some(1),
                limit: Some(2),
                enable_total_record_count: false,
                ..Default::default()
            };
            let library = Arc::clone(&library);
            async move {
                let result = library.query_items(&query).await.unwrap();
                (result.items.len(), result.total_record_count)
            }
        };
        assert_eq!(uncounted(false).await, (2, 4));
        assert_eq!(uncounted(true).await, (2, 2));
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one fixture exercises live collection policy across recursive and direct Folder paths"
    )]
    async fn collection_display_options_are_live_scoped_and_match_recursive_and_plain_folder_paths()
    {
        use ferrofin_model::{dto::SortOrder, live_tv::ItemSortBy};
        use ferrofin_traits::collections::{CollectionCreationOptions, CollectionManager};
        let db = test_db().await;
        let config = Arc::new(CollapsingConfiguration::default());
        let temporary_paths = tempfile::tempdir().unwrap();
        let base = manager(&db);
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            base.items.clone(),
            Arc::new(crate::LocalizationManager::new("US")),
            temporary_paths.path().to_string_lossy().into_owned(),
        ));
        let library = Arc::new(
            base.with_dashboard_configuration(config.clone())
                .with_visibility(visibility),
        );
        let folder = Uuid::new_v4();
        seed_named_item(&db, folder, BaseItemKind::CollectionFolder, "Library").await;
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::new_v4()).await;
        let paths: Arc<dyn ferrofin_traits::system::ServerApplicationPaths> = {
            let temp = temporary_paths.path();
            Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
                temp.to_str().unwrap(),
                temp.join("log").to_str().unwrap(),
                temp.join("config").to_str().unwrap(),
                temp.join("cache").to_str().unwrap(),
                temp.join("web").to_str().unwrap(),
            ))
        };
        let collections: Arc<dyn CollectionManager> =
            Arc::new(crate::collection_manager::FerrofinCollectionManager::new(
                db.clone(),
                library.clone(),
                Arc::new(
                    crate::linked_children_service::FerrofinLinkedChildrenService::new(db.clone()),
                ),
                paths,
            ));
        library.attach_collections(&collections);
        let mut rows = Vec::new();
        for (kind, name) in [
            (BaseItemKind::Movie, "Alpha movie"),
            (BaseItemKind::Series, "Bravo series"),
            (BaseItemKind::Video, "Charlie video"),
        ] {
            let id = Uuid::new_v4();
            seed_named_item(&db, id, kind, name).await;
            let mut item = crate::test_support::fetch_item(&db, id).await;
            item.parent_id = Some(guid_to_db(folder));
            item.top_parent_id = Some(guid_to_db(folder));
            item.sort_name = Some(name.to_lowercase());
            item.is_folder = crate::kinds::is_folder(kind);
            item.clean_name = Some(crate::text_util::get_clean_value(name));
            library.persistence.save_items(&[item]).await.unwrap();
            rows.push(id);
        }
        let episode = Uuid::new_v4();
        seed_named_item(&db, episode, BaseItemKind::Episode, "Unplayed episode").await;
        let mut episode_row = crate::test_support::fetch_item(&db, episode).await;
        episode_row.parent_id = Some(guid_to_db(rows[1]));
        episode_row.series_id = Some(guid_to_db(rows[1]));
        episode_row.media_type = Some("Video".into());
        episode_row.top_parent_id = Some(guid_to_db(folder));
        library
            .persistence
            .save_items(&[episode_row])
            .await
            .unwrap();
        // Scanning persists the ancestry closure separately from the item row.
        // Folder played counts use these leaf descendants, not ParentId alone.
        library
            .persistence
            .set_ancestors(episode, &[rows[1], folder])
            .await
            .unwrap();
        for (id, name) in rows.iter().zip([
            "Zulu movie collection",
            "Alpha show collection",
            "Video collection",
        ]) {
            collections
                .create_collection(&CollectionCreationOptions {
                    name: name.into(),
                    item_id_list: vec![*id],
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let query = InternalItemsQuery {
            user: Some(Arc::new(user)),
            parent_id: folder,
            parent_type: Some(BaseItemKind::CollectionFolder),
            recursive: true,
            apply_folder_display_options: true,
            include_item_types: vec![
                BaseItemKind::Movie,
                BaseItemKind::Series,
                BaseItemKind::Video,
            ],
            order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
            ..Default::default()
        };
        let names = |result: QueryResult<BaseItemEntity>| {
            result
                .items
                .into_iter()
                .map(|item| item.name.unwrap())
                .collect::<Vec<_>>()
        };
        for (movies, shows, expected) in [
            (
                false,
                false,
                vec!["Alpha movie", "Bravo series", "Charlie video"],
            ),
            (
                true,
                false,
                vec!["Bravo series", "Charlie video", "Zulu movie collection"],
            ),
            (
                false,
                true,
                vec!["Alpha movie", "Alpha show collection", "Charlie video"],
            ),
            (
                true,
                true,
                vec![
                    "Alpha show collection",
                    "Video collection",
                    "Zulu movie collection",
                ],
            ),
        ] {
            {
                let mut settings = config.0.lock().unwrap();
                settings.enable_grouping_movies_into_collections = movies;
                settings.enable_grouping_shows_into_collections = shows;
            }
            assert_eq!(
                names(library.query_items(&query).await.unwrap()),
                expected,
                "live {movies}/{shows}"
            );
            let plain = InternalItemsQuery {
                recursive: false,
                ..query.clone()
            };
            let expected_plain = if movies && shows {
                vec![
                    "Alpha show collection",
                    "Charlie video",
                    "Zulu movie collection",
                ]
            } else {
                expected.clone()
            };
            assert_eq!(
                names(library.query_items(&plain).await.unwrap()),
                expected_plain,
                "plain live {movies}/{shows}"
            );
            assert_eq!(
                names(
                    library
                        .query_items(&InternalItemsQuery {
                            is_played: Some(false),
                            ..plain
                        })
                        .await
                        .unwrap()
                ),
                ["Alpha movie", "Bravo series", "Charlie video"]
            );
        }
        assert_eq!(
            names(
                library
                    .query_items(&InternalItemsQuery {
                        apply_folder_display_options: false,
                        ..query.clone()
                    })
                    .await
                    .unwrap()
            ),
            ["Alpha movie", "Bravo series", "Charlie video"],
            "internal queries do not inherit Folder options"
        );
        for bypass in [
            InternalItemsQuery {
                collapse_box_set_items: Some(false),
                ..query.clone()
            },
            InternalItemsQuery {
                is_played: Some(false),
                ..query.clone()
            },
            InternalItemsQuery {
                force_direct: true,
                ..query.clone()
            },
        ] {
            assert_eq!(
                names(library.query_items(&bypass).await.unwrap()),
                ["Alpha movie", "Bravo series", "Charlie video"]
            );
        }
        assert_eq!(
            names(
                library
                    .query_items(&InternalItemsQuery {
                        is_played: Some(false),
                        collapse_box_set_items: Some(true),
                        ..query.clone()
                    })
                    .await
                    .unwrap()
            ),
            [
                "Alpha show collection",
                "Video collection",
                "Zulu movie collection"
            ],
            "recursive explicit true survives a failed auto-collapse allow-list gate"
        );
        let plain = InternalItemsQuery {
            recursive: false,
            ..query.clone()
        };
        assert_eq!(
            names(
                library
                    .query_items(&InternalItemsQuery {
                        name_contains: Some("does not exist".into()),
                        index_number: Some(99),
                        parent_index_number: Some(42),
                        source_types: vec![ferrofin_traits::options::SourceType::Channel],
                        ..plain.clone()
                    })
                    .await
                    .unwrap()
            ),
            [
                "Alpha show collection",
                "Charlie video",
                "Zulu movie collection"
            ],
            "plain Filter ignores unsupported query fields and accepts null parent indices"
        );
        assert!(
            library
                .query_items(&InternalItemsQuery {
                    name_starts_with: Some(" ".into()),
                    ..plain.clone()
                })
                .await
                .unwrap()
                .items
                .is_empty(),
            "initial Filter treats whitespace as a real prefix"
        );
        let plain_items = library.query_items(&plain).await.unwrap().items;
        let last_collection = Uuid::parse_str(&plain_items.last().unwrap().id).unwrap();
        let adjacent = library
            .query_items(&InternalItemsQuery {
                adjacent_to: Some(last_collection),
                ..plain.clone()
            })
            .await
            .unwrap();
        assert_eq!(adjacent.total_record_count, 2);
        assert_eq!(names(adjacent), ["Charlie video", "Zulu movie collection"]);
        let items = library
            .query_items(&InternalItemsQuery {
                adjacent_to: Some(Uuid::new_v4()),
                ..plain.clone()
            })
            .await
            .unwrap()
            .items;
        assert!(items.is_empty(), "{items:?}");

        assert_eq!(
            names(library.query_items(&plain).await.unwrap()),
            [
                "Alpha show collection",
                "Charlie video",
                "Zulu movie collection"
            ],
            "plain path groups only Movie/Series, even with both flags true"
        );
        let page = library
            .query_items(&InternalItemsQuery {
                start_index: Some(1),
                limit: Some(1),
                ..plain.clone()
            })
            .await
            .unwrap();
        assert_eq!(page.total_record_count, 3);
        assert_eq!(names(page), ["Charlie video"]);
        let outside = library
            .query_items(&InternalItemsQuery {
                start_index: Some(99),
                limit: Some(1),
                ..plain.clone()
            })
            .await
            .unwrap();
        assert_eq!(outside.total_record_count, 3);
        assert!(outside.items.is_empty(), "{:?}", outside.items);
        assert!(
            library
                .query_items(&InternalItemsQuery {
                    name_starts_with: Some("A".into()),
                    ..plain.clone()
                })
                .await
                .unwrap()
                .items
                .is_empty(),
            "plain path filters member names before substitution and rechecks collection names afterwards"
        );
        assert_eq!(
            names(
                library
                    .query_items(&InternalItemsQuery {
                        name_starts_with: Some("A".into()),
                        ..query
                    })
                    .await
                    .unwrap()
            ),
            ["Alpha show collection"],
            "recursive path defers letters until after substitution"
        );
        {
            let mut settings = config.0.lock().unwrap();
            settings.enable_grouping_movies_into_collections = false;
            settings.enable_grouping_shows_into_collections = false;
        }
        assert_eq!(
            names(
                library
                    .query_items(&InternalItemsQuery {
                        collapse_box_set_items: Some(true),
                        ..plain
                    })
                    .await
                    .unwrap()
            ),
            ["Alpha movie", "Bravo series", "Charlie video"],
            "plain explicit true does not override both disabled settings"
        );
    }

    /// A row of `kind` at `path` (if any) hanging off `parent`.
    fn content_row(
        kind: BaseItemKind,
        path: Option<&str>,
        parent: Option<&BaseItemEntity>,
    ) -> BaseItemEntity {
        BaseItemEntity {
            id: guid_to_db(Uuid::new_v4()),
            type_: kind.stored_type_name().expect("a stored kind").to_owned(),
            path: path.map(str::to_owned),
            parent_id: parent.map(|parent| parent.id.clone()),
            is_folder: crate::kinds::is_folder(kind),
            ..Default::default()
        }
    }

    /// `BaseItem.ContainingFolderPath` and its overrides (`Video`, `Playlist`,
    /// the by-name items, `LiveTvProgram`).
    #[tokio::test]
    async fn the_containing_folder_follows_upstreams_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let list_dir = tmp.path().join("playlists").join("Road.Trip");
        std::fs::create_dir_all(&list_dir).expect("playlist folder");
        let list_dir = list_dir.to_string_lossy().into_owned();
        let disc = {
            let mut row = content_row(BaseItemKind::Movie, Some("/m/Rip (2001)"), None);
            row.data = Some(r#"{"VideoType":"Dvd"}"#.to_owned());
            row
        };
        let cases = [
            (
                content_row(BaseItemKind::Folder, Some("/m/Sets"), None),
                Some("/m/Sets"),
            ),
            (
                content_row(BaseItemKind::Movie, Some("/m/Heat (1995)/Heat.mkv"), None),
                Some("/m/Heat (1995)"),
            ),
            (disc, Some("/m/Rip (2001)")),
            (
                content_row(BaseItemKind::Genre, Some("/meta/Genre/Rock"), None),
                Some("/meta/Genre/Rock"),
            ),
            (
                content_row(BaseItemKind::Person, Some("/meta/People/A/Ada"), None),
                Some("/meta/People/A/Ada"),
            ),
            (
                content_row(BaseItemKind::Year, Some("/meta/Year/1998"), None),
                Some("/meta/Year/1998"),
            ),
            (
                content_row(BaseItemKind::Playlist, Some("/m/lists/road.m3u"), None),
                Some("/m/lists"),
            ),
            (
                content_row(BaseItemKind::Playlist, Some(&list_dir), None),
                Some(list_dir.as_str()),
            ),
            (
                content_row(BaseItemKind::Movie, Some("/x.mkv"), None),
                Some("/"),
            ),
            (content_row(BaseItemKind::Movie, None, None), None),
        ];
        for (row, expected) in cases {
            let folder = match row.path.as_deref() {
                Some(path) => containing_folder_path(&row, path).await,
                None => None,
            };
            assert_eq!(
                folder.as_deref(),
                expected,
                "{} at {:?}",
                row.type_,
                row.path
            );
        }
    }

    /// `GetConfiguredContentType(item)`: the override naming the item's
    /// containing folder exactly, and a library's own type for its
    /// `CollectionFolder`.
    #[tokio::test]
    async fn the_configured_content_type_is_the_override_on_the_items_folder() {
        use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
        use ferrofin_model::dto::NameValuePair;
        use ferrofin_traits::library::VirtualFolderManager;
        let tmp = tempfile::tempdir().expect("tempdir");
        let media = tmp.path().join("movies");
        std::fs::create_dir_all(&media).expect("media");
        let db = test_db().await;
        let vf = Arc::new(crate::FerrofinVirtualFolderManager::new(
            tmp.path().join("views"),
        ));
        let cf = vf
            .add_virtual_folder(
                "Movies",
                Some(ferrofin_model::entities::CollectionTypeOptions::movies),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: media.to_string_lossy().into_owned(),
                    }],
                    ..Default::default()
                },
            )
            .await
            .expect("library")
            .expect("its collection folder");
        let config = Arc::new(CollapsingConfiguration::default());
        config.0.lock().unwrap().content_types = vec![NameValuePair {
            name: Some("/m/mixed/Blade (1998)".to_owned()),
            value: Some("movies".to_owned()),
        }];
        let mgr = manager(&db)
            .with_virtual_folders(vf)
            .with_dashboard_configuration(config);
        let folder = content_row(BaseItemKind::Series, Some("/m/mixed/Blade (1998)"), None);
        let file = content_row(
            BaseItemKind::Movie,
            Some("/m/mixed/Blade (1998)/b.mkv"),
            None,
        );
        let above = content_row(BaseItemKind::Folder, Some("/m/mixed"), None);
        let below = content_row(BaseItemKind::Folder, Some("/m/mixed/Blade (1998)/x"), None);
        let library = BaseItemEntity {
            id: guid_to_db(cf),
            ..content_row(BaseItemKind::CollectionFolder, Some("/views/Movies"), None)
        };
        for (row, expected) in [
            (&folder, Some(CollectionType::movies)),
            (&file, Some(CollectionType::movies)),
            (&above, None),
            (&below, None),
            (&library, Some(CollectionType::movies)),
        ] {
            assert_eq!(
                mgr.get_configured_content_type(row).await.unwrap(),
                expected,
                "{:?}",
                row.path
            );
        }
    }

    /// `GetInheritedContentType(item)`: the type of the library holding the
    /// item's top folder; in a mixed library, the configured type of the
    /// parent farthest from the item, whatever the nearer ones say.
    #[tokio::test]
    async fn the_inherited_content_type_is_the_librarys_else_the_farthest_override() {
        use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
        use ferrofin_model::dto::NameValuePair;
        use ferrofin_traits::library::VirtualFolderManager;
        let tmp = tempfile::tempdir().expect("tempdir");
        let movies = tmp.path().join("movies");
        let mixed = tmp.path().join("mixed");
        std::fs::create_dir_all(&movies).expect("movies");
        std::fs::create_dir_all(&mixed).expect("mixed");
        let (movies, mixed) = (
            movies.to_string_lossy().into_owned(),
            mixed.to_string_lossy().into_owned(),
        );
        let db = test_db().await;
        let vf = Arc::new(crate::FerrofinVirtualFolderManager::new(
            tmp.path().join("views"),
        ));
        for (name, kind, location) in [
            (
                "Movies",
                ferrofin_model::entities::CollectionTypeOptions::movies,
                &movies,
            ),
            (
                "Mixed",
                ferrofin_model::entities::CollectionTypeOptions::mixed,
                &mixed,
            ),
        ] {
            vf.add_virtual_folder(
                name,
                Some(kind),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: location.clone(),
                    }],
                    ..Default::default()
                },
            )
            .await
            .expect("library");
        }
        let config = Arc::new(CollapsingConfiguration::default());
        let a = format!("{mixed}/A");
        let b = format!("{a}/B");
        config.0.lock().unwrap().content_types = [(&b, "tvshows"), (&a, "movies")]
            .into_iter()
            .map(|(name, value)| NameValuePair {
                name: Some(name.clone()),
                value: Some(value.to_owned()),
            })
            .collect();
        let root = content_row(BaseItemKind::AggregateFolder, Some("/config/root"), None);
        let movies_location = content_row(BaseItemKind::Folder, Some(&movies), Some(&root));
        let movie = content_row(
            BaseItemKind::Movie,
            Some(&format!("{movies}/Heat/Heat.mkv")),
            Some(&movies_location),
        );
        let mixed_location = content_row(BaseItemKind::Folder, Some(&mixed), Some(&root));
        let folder_a = content_row(BaseItemKind::Folder, Some(&a), Some(&mixed_location));
        let folder_b = content_row(BaseItemKind::Folder, Some(&b), Some(&folder_a));
        let video = content_row(
            BaseItemKind::Video,
            Some(&format!("{b}/x.mkv")),
            Some(&folder_b),
        );
        let loose = content_row(
            BaseItemKind::Video,
            Some(&format!("{mixed}/y.mkv")),
            Some(&mixed_location),
        );
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[
                root,
                movies_location,
                movie.clone(),
                mixed_location,
                folder_a,
                folder_b,
                video.clone(),
                loose.clone(),
            ])
            .await
            .expect("rows");
        let mgr = manager(&db)
            .with_virtual_folders(vf)
            .with_dashboard_configuration(config);
        assert_eq!(
            mgr.get_inherited_content_type(&movie).await.unwrap(),
            Some(CollectionType::movies)
        );
        assert_eq!(
            mgr.get_inherited_content_type(&video).await.unwrap(),
            Some(CollectionType::movies),
            "A, the farther overridden parent, not B"
        );
        assert_eq!(mgr.get_inherited_content_type(&loose).await.unwrap(), None);
    }

    /// A cycle in stored `ParentId`s ends the walk instead of looping.
    #[tokio::test]
    async fn a_parent_cycle_ends_the_walk() {
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let first = content_row(BaseItemKind::Folder, Some("/m/a"), None);
        let second = content_row(BaseItemKind::Folder, Some("/m/a/b"), Some(&first));
        store
            .save_items(&[first.clone(), second.clone()])
            .await
            .expect("rows");
        // Re-saved once its parent row exists, so the parent key holds.
        let first = BaseItemEntity {
            parent_id: Some(second.id.clone()),
            ..first
        };
        store
            .save_items(std::slice::from_ref(&first))
            .await
            .expect("the cycle");
        let parents = manager(&db).parents_of(&first).await.unwrap();
        assert_eq!(parents.len(), 1, "the second row, then back to the first");
    }
}
