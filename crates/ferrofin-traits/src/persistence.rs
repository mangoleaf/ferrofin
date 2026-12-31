//! Persistence-layer **repository** traits — the storage seam.
//!
//! Port of the `IItemRepository` / `I*Repository` / `I*Service` interfaces in
//! `MediaBrowser.Controller.Persistence`. These sit *below* the manager traits
//! in [`crate::library`]: managers orchestrate business logic and delegate raw
//! row access to these repositories, whose implementations (Wave 6,
//! `ferrofin-core`) talk to `ferrofin-db`.
//!
//! Port rules applied throughout:
//! - Item **identity** arguments become [`uuid::Uuid`].
//! - Items **out of a repository** are `ferrofin-db` entities (the persisted row
//!   structs), never the un-ported C# `BaseItem` domain object. So
//!   `RetrieveItem(Guid) -> BaseItem` becomes
//!   `retrieve_item(&self, id: Uuid) -> Result<Option<BaseItemEntity>, _>`.
//! - `QueryResult<T>` is reused from [`ferrofin_model::querying::QueryResult`].
//! - `Task<T>` methods become `async fn -> Result<T, ServiceError>`; the
//!   synchronous C# methods stay `async` here too, since a real repository does
//!   I/O regardless of the C# signature's blocking shape.
//! - `IProgress`/`CancellationToken` parameters are dropped for v1.
//!
//! Every trait is object-safe (no generic methods, no `impl Trait` returns, no
//! `Self`-by-value) because `AppState` stores them behind `Arc<dyn _>`; each
//! carries a `_assert_object_safe_*` compile-time assertion.

use std::collections::HashMap;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::{
    AttachmentStreamInfoEntity, BaseItemEntity, ChapterEntity, KeyframeDataEntity,
    MediaStreamInfoEntity, PeopleEntity,
};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::sql::QueryBuilder;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::ItemCounts;
use ferrofin_model::entities::{ImageType, MediaStreamType, MetadataField};
use ferrofin_model::querying::{QueryFiltersLegacy, QueryResult};
use ferrofin_util::change_watch::Watch;
use uuid::Uuid;

use crate::error::ServiceError;
use crate::options::{InternalItemsQuery, InternalPeopleQuery, ItemImageInfo};

/// A genre/studio/artist row paired with its aggregated item counts.
///
/// Port of the C# `(BaseItem Item, ItemCounts ItemCounts)` value tuple returned
/// by `IItemRepository.GetGenres`/`GetStudios`/`GetArtists`/…; a named struct
/// reads better across a trait boundary than a bare tuple and can grow fields.
#[derive(Debug, Clone)]
pub struct ItemWithCounts {
    /// The by-name item row (a genre, studio, artist, …).
    pub item: BaseItemEntity,
    /// Its aggregated counts by child item kind.
    pub counts: ItemCounts,
}

/// Played/total pair returned by the descendant-count queries.
///
/// Port of the C# `(int Played, int Total)` value tuple used across
/// [`ItemCountService`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayedAndTotal {
    /// Number of played descendant items.
    pub played: i32,
    /// Total number of descendant items.
    pub total: i32,
}

/// Counts of an owner's playable special features and local trailers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtraCounts {
    /// Extras included in Jellyfin's `BaseItem.DisplayExtraTypes`.
    pub special_features: i32,
    /// Extras whose type is `Trailer`.
    pub local_trailers: i32,
}

/// A folder's stored value of a children-derived column next to the value
/// its descendants give it now
/// ([`ItemPersistenceService::folder_run_time_sums`],
/// [`ItemPersistenceService::folder_last_media_added`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderAggregate<T> {
    /// The column as stored.
    pub stored: Option<T>,
    /// The value the descendants give it; `None` when there is none to give
    /// (no descendant carries it).
    pub aggregate: Option<T>,
}

/// Filter selecting media streams to fetch.
///
/// Port of `MediaBrowser.Controller.Persistence.MediaStreamQuery`.
#[derive(Debug, Clone, Default)]
pub struct MediaStreamQuery {
    /// The owning item's identifier.
    pub item_id: Uuid,
    /// Restrict to a single stream type, when set.
    pub stream_type: Option<MediaStreamType>,
    /// Restrict to a single stream index, when set.
    pub index: Option<i32>,
}

/// An immediate Folder child together with the source of its membership.
/// Linked-only children need the owning playlist/collection's per-user check;
/// a physical child that is also linked retains its physical membership.
#[derive(Debug, Clone)]
pub struct FolderChild {
    /// The stored child row.
    pub item: BaseItemEntity,
    /// True when membership comes only from a LinkedChildren edge.
    pub linked: bool,
}

/// Filter selecting media attachments to fetch.
///
/// Port of `MediaBrowser.Controller.Persistence.MediaAttachmentQuery`.
#[derive(Debug, Clone, Default)]
pub struct MediaAttachmentQuery {
    /// The owning item's identifier.
    pub item_id: Uuid,
    /// Restrict to a single attachment index, when set.
    pub index: Option<i32>,
}

/// The user-data facts `TVSeriesManager` reads through `IUserDataManager`
/// while deciding one series' next-up pick, for one episode.
///
/// C# asks the user-data manager per episode (`DetermineNextEpisode`'s
/// `Played` and `PlaybackPositionTicks` reads, `GetMostRecentlyPlayedVersion`'s
/// `LastPlayedDate` read across the episode's versions). The Rust manager has
/// no database of its own, so the next-up service answers those reads in the
/// same batch that produced the rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NextUpEpisodeUserData {
    /// `UserItemData.Played` on the episode's own row.
    pub played: bool,
    /// The greatest `PlaybackPositionTicks` over the episode and every
    /// alternate version of it (C# `Video.GetAllVersions()`): the value
    /// `DetermineNextEpisode` inspects when resumable picks are excluded.
    pub playback_position_ticks: i64,
    /// The most recent `LastPlayedDate` over the episode and its versions
    /// (C# `GetMostRecentlyPlayedVersion`), `None` when no version carries a
    /// date.
    pub last_played_date: Option<chrono::DateTime<chrono::Utc>>,
    /// The alternate versions (they have a `PrimaryVersionId`) that date is on,
    /// in no order: `GetMostRecentlyPlayedVersion`'s played version is the one of
    /// them `GetAllVersions` lists first. An alternate that is one of them names
    /// itself alone, since that list starts with it. Any other episode names
    /// none when no version carries a date or the primary has the latest one,
    /// the cases in which `GetPreferredVersion` keeps the pick.
    pub played_versions: Vec<Uuid>,
}

/// An episode a next-up batch names: what `DetermineNextEpisode` reads of it,
/// not its row.
///
/// C# hands back whole `BaseItem`s, but the manager only compares these
/// episodes and dates them: a series' last watched episode is never shown, and
/// its pick, a special included, is shown only when it lands on the requested
/// page. So the batch carries this much, and the manager reads the full rows of
/// the page's picks afterwards with [`NextUpService::get_next_up_episode_rows`].
///
/// A special (season 0) also carries the three `Airs*` members of its `Data`
/// blob, which place it among the regular episodes in `AiredEpisodeOrder`. The
/// other episodes come from pools that leave season 0 out, and carry none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NextUpEpisode {
    /// The stored id, as [`BaseItemEntity::id`].
    pub id: String,
    /// `ParentIndexNumber`: the season number.
    pub parent_index_number: Option<i64>,
    /// `IndexNumber`: the episode number.
    pub index_number: Option<i64>,
    /// `PremiereDate`: breaks a tie between two episodes in aired order.
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    /// `Episode.AirsBeforeSeasonNumber`, a special's: the season it airs
    /// before. `None` for any other episode.
    pub airs_before_season_number: Option<i64>,
    /// `Episode.AirsAfterSeasonNumber`, a special's: the season it airs after.
    /// `None` for any other episode.
    pub airs_after_season_number: Option<i64>,
    /// `Episode.AirsBeforeEpisodeNumber`, a special's: the episode it airs
    /// before. `None` for any other episode.
    pub airs_before_episode_number: Option<i64>,
}

/// Result of a batched next-up query for a single series.
///
/// Port of `MediaBrowser.Controller.Persistence.NextUpEpisodeBatchResult`. Each
/// `BaseItem?` field becomes an `Option<NextUpEpisode>`, and the specials list
/// a `Vec<NextUpEpisode>` (see [`NextUpEpisode`] for why neither is the row).
#[derive(Debug, Clone, Default)]
pub struct NextUpEpisodeBatchResult {
    /// The highest played season/episode.
    pub last_watched: Option<NextUpEpisode>,
    /// The next unwatched episode after the last watched position.
    pub next_up: Option<NextUpEpisode>,
    /// Specials that may air between episodes (only when specials were requested).
    pub specials: Vec<NextUpEpisode>,
    /// The most recently played episode, for rewatching mode.
    pub last_watched_for_rewatching: Option<NextUpEpisode>,
    /// The next played episode, for rewatching mode.
    pub next_played_for_rewatching: Option<NextUpEpisode>,
    /// The user-data facts for every episode this result names, keyed by its
    /// stored id ([`NextUpEpisode::id`]). Not a C# field: it stands in for the
    /// `IUserDataManager` reads the C# manager makes per episode.
    pub user_data: HashMap<String, NextUpEpisodeUserData>,
}

/// The playlist-access columns a playlist read carries alongside its member
/// rows: the `FerrofinPlaylists` meta row (owner + open-access) and the caller's
/// own `FerrofinPlaylistShares` row, exactly as stored.
///
/// Left as raw storage values because the visibility rules (C#
/// `Playlist.IsVisible` plus the owner/`CanEdit` split) are the playlist
/// manager's to apply — the repository only reads.
#[derive(Debug, Clone)]
pub struct PlaylistAccessColumns {
    /// `FerrofinPlaylists.OwnerUserId` (`None` for a legacy playlist, an older
    /// build's user-less API-key create, or a `Data` naming no owner).
    pub owner_user_id: Option<String>,
    /// `FerrofinPlaylists.OpenAccess` (`None` only when the meta row is absent).
    pub open_access: Option<bool>,
    /// The caller's `FerrofinPlaylistShares.CanEdit` (`None` when not shared).
    pub share_can_edit: Option<bool>,
}

/// A playlist's entries, each distinct member row held once.
///
/// A playlist may name one item any number of times, and any signed-in user
/// can grow one, so a row per entry would let the repeats set a read's memory.
/// Upstream's `Folder.ResolveLinkedChildren` likewise resolves each distinct id
/// once and shares the item between the entries naming it.
#[derive(Debug, Clone, Default)]
pub struct PlaylistMembers {
    /// Each distinct member row once, in the order it first appears.
    pub items: Vec<BaseItemEntity>,
    /// The entries in playlist (link) order, each an index into
    /// [`items`](Self::items). An index past `items` names no row.
    pub entries: Vec<usize>,
}

impl PlaylistMembers {
    /// One row per entry, in link order, repeats kept.
    ///
    /// Entries naming each row at most once, in row order (any playlist of
    /// distinct members, paged or filtered), keep their rows in place. Otherwise
    /// a row moves into its last entry and is cloned for the earlier ones. A row
    /// no entry names is dropped.
    #[must_use]
    pub fn into_entry_rows(self) -> Vec<BaseItemEntity> {
        let mut items = self.items;
        if self.entries.windows(2).all(|pair| pair[0] < pair[1]) {
            let mut kept = self.entries.iter().peekable();
            let mut position = 0;
            items.retain(|_| {
                let keep = kept.next_if_eq(&&position).is_some();
                position += 1;
                keep
            });
            return items;
        }
        let mut uses = vec![0_usize; items.len()];
        for &index in &self.entries {
            if let Some(count) = uses.get_mut(index) {
                *count += 1;
            }
        }
        let mut rows = Vec::with_capacity(self.entries.len());
        for &index in &self.entries {
            let (Some(count), Some(item)) = (uses.get_mut(index), items.get_mut(index)) else {
                continue;
            };
            *count -= 1;
            rows.push(if *count == 0 {
                std::mem::take(item)
            } else {
                item.clone()
            });
        }
        rows
    }
}

/// A playlist's members, plus the caller's access columns.
///
/// `access` is `None` exactly when the playlist has no member rows — the join
/// then cannot tell "empty playlist" from "missing/invisible playlist", so the
/// caller resolves access separately.
#[derive(Debug, Clone)]
pub struct PlaylistItemsWithAccess {
    /// The member rows, each distinct one once, and the entries in link order.
    pub members: PlaylistMembers,
    /// The access columns repeated on every member row (`None` if there are none).
    pub access: Option<PlaylistAccessColumns>,
}

/// Reads and queries persisted [`BaseItemEntity`] rows.
///
/// Port of `IItemRepository`. Generic C# helpers (`GetGenres`/`GetStudios`/…)
/// collapse to concrete methods returning [`ItemWithCounts`]; the domain
/// `BaseItem` return type becomes [`BaseItemEntity`].
///
/// A row whose stored `Type` names no item kind (a removed plugin's item, say)
/// reads as absent from every method returning rows, as upstream's
/// `DeserializeBaseItem` returns null for it; ids and counts still include it.
#[async_trait]
pub trait ItemRepository: Send + Sync {
    /// Retrieves a single item row by id, or `None` if it does not exist.
    async fn retrieve_item(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError>;

    /// The stored rows of the given items, in as few queries as the
    /// host-variable limit allows (padded chunks of `Backend::list_max` ids
    /// each).
    ///
    /// The batch twin of [`retrieve_item`](Self::retrieve_item), for the
    /// library scan: it needs what is already stored for the items it planned
    /// (whether each one exists at all, and later its dates, `Data` and lock
    /// state), and asking once per item is an N-query per scan.
    ///
    /// Returns rows only for ids that exist, in no particular order; an id with
    /// no row is simply absent. Callers bound their own memory by how many ids
    /// they ask for at once — every row is the whole `BaseItems` row.
    ///
    /// # Errors
    /// Propagates the repository failure.
    async fn retrieve_items(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Applies the pinned `UserViewBuilder.Filter` rules to already-visible
    /// immediate children. Preserves input order; sorting, grouping, adjacency,
    /// counting and paging belong to the caller. Request-only query filters
    /// outside that source whitelist are ignored.
    async fn filter_folder_children(
        &self,
        rows: Vec<BaseItemEntity>,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let _ = (rows, filter);
        Err(ServiceError::backend(
            "folder child filtering is not implemented",
        ))
    }

    /// Sorts an already-filtered child set without grouping or paging. Name
    /// sorts use the pinned stable ordinal comparison and `AiredEpisodeOrder`
    /// the stable aired-order comparer (non-episodes after the episodes); an
    /// empty OrderBy keeps input order. Other sorts retain the repository's
    /// existing consumer.
    async fn sort_folder_children(
        &self,
        rows: Vec<BaseItemEntity>,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let _ = (rows, filter);
        Err(ServiceError::backend(
            "folder child sorting is not implemented",
        ))
    }

    /// Loads immediate physical children followed by linked children in source
    /// order. Does not filter, group or page; the Folder consumer applies access
    /// and the pinned GetResult pipeline to these rows.
    async fn get_folder_children(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<FolderChild>, ServiceError> {
        let _ = query;
        Err(ServiceError::backend("folder children are not implemented"))
    }

    /// Batch extra owners for video versions and the series allowed to group.
    async fn get_extra_owner_ids_batch(
        &self,
        items: &[BaseItemEntity],
        grouped_series: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<Uuid>>, ServiceError> {
        let _ = grouped_series;
        Ok(items
            .iter()
            .filter_map(|item| {
                let id = Uuid::parse_str(&item.id).ok()?;
                Some((id, vec![id]))
            })
            .collect())
    }

    /// The library ids `user` is allowed to see — the collection folders and
    /// views left after `BlockedMediaFolders`, `EnableAllFolders` and
    /// `EnabledFolders` are applied.
    ///
    /// This is the per-user gate itself, not the unfiltered folder list that
    /// `UserViewManager::get_user_views` returns (which leaves the filtering to
    /// the query pipeline). Anything deciding what a user may be TOLD about —
    /// as opposed to what a query returns — has to ask this, or it will treat
    /// every library as visible to everybody.
    async fn visible_library_ids(&self, user: &UserEntity) -> Result<Vec<Uuid>, ServiceError>;

    /// The item query whose access settings bound what `user` may see through
    /// the items behind a name, or `None` when no library, parental rating or
    /// tag rule hides anything from them.
    ///
    /// Port of `PersonsController.BuildAccessFilter` (Jellyfin 12.2): an
    /// `InternalItemsQuery(user) { IncludeOwnedItems = true }` with the user's
    /// restrictions resolved and `ConfigureUserAccess` applied, built only when
    /// `User.HasContentRestrictions()`. Repositories must supply policy
    /// evaluation; the default fails closed.
    async fn build_access_filter(
        &self,
        _user: &UserEntity,
    ) -> Result<Option<InternalItemsQuery>, ServiceError> {
        Err(ServiceError::backend("access filtering is not configured"))
    }

    /// The database search provider's candidates for `query`, best score
    /// first, ties in `Id` order, at most `query.limit` (100 when `None`).
    ///
    /// Port of `SqlSearchProvider.SearchAsync` (v12.4): items that are not
    /// virtual whose `CleanName`, `OriginalTitle` or `SortName` holds the
    /// term, within the query's types, media types and parent and, for a
    /// `user`, what `SearchQueryAccessFilter.Build` lets them see, less the
    /// playlists a listing hides from them; a version whose primary also matched
    /// is left out. Scores are 100 for the whole
    /// `CleanName`, 80 for a prefix of it, 75 for the term followed by a space
    /// anywhere in it and 50 otherwise. Repositories must supply the query;
    /// the default fails closed.
    async fn search_provider_candidates(
        &self,
        _query: &crate::library::SearchProviderQuery,
        _user: Option<&UserEntity>,
    ) -> Result<crate::library::SearchResults, ServiceError> {
        Err(ServiceError::backend(
            "search candidates are not implemented",
        ))
    }

    /// Returns the ids of every item whose metadata the user has **locked**
    /// (`IsLocked = 1`).
    ///
    /// The library scan needs each item's lock state, and asking per item cost
    /// it a full `SELECT *` row hydration for one boolean. Locked items are
    /// rare — usually none — so the whole answer is one small query, and the
    /// scan reads it from the returned set instead.
    async fn locked_item_ids(&self) -> Result<Vec<Uuid>, ServiceError>;

    /// Walks the `ParentId` chain from `item_id` upward in a single query
    /// (recursive CTE), returning ancestors nearest-first. Returns `None` if
    /// the starting item does not exist.
    async fn get_ancestor_chain(
        &self,
        item_id: Uuid,
    ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError>;

    /// Runs a query and returns a page of item rows plus the total count. Its
    /// own query is `BaseItemRepository.GetItems`, so with
    /// [`InternalItemsQuery::enable_total_record_count`] off the total is the
    /// page's own length; the folders view it answers first totals every row,
    /// as upstream's `SortAndPage` does.
    async fn get_items(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError>;

    /// Returns just the ids of the items matching the query.
    async fn get_item_ids(&self, filter: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError>;

    /// Returns the full (unpaginated) list of item rows matching the query.
    async fn get_item_list(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// [`Self::get_item_list`]'s rows, in its order, carrying only what a
    /// season's episode filter and its sorts read: `Id`, `Type`, `ParentId`,
    /// `SeasonId`, `ChannelId`, `Path`, `IndexNumber`, `ParentIndexNumber`,
    /// `PremiereDate`, `PresentationUniqueKey`, `SortName`, and `Data` where it
    /// names an `Airs*` member. A repository may leave every other
    /// column at its default; this default returns the full rows.
    ///
    /// A series' episode listing reads all of its rows to place one season's,
    /// then [`Self::retrieve_items`] the full rows of those it lists.
    ///
    /// # Errors
    /// Propagates the repository failure.
    async fn get_episode_order_rows(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.get_item_list(filter).await
    }

    /// Returns `(Id, CleanName)` for every row matching the query, under the
    /// same predicates and paging as [`Self::get_item_list`], ordered by the
    /// filter's sort keys. Like the ids-only reads, the concrete projection
    /// keeps a row of an unknown stored `Type`, which `get_item_list` skips.
    ///
    /// Rows that tie on every sort key may come back in a different order from
    /// `get_item_list`, so a page that ends inside such a tie can hold other
    /// tied rows: a narrower projection can drive the query from another index.
    ///
    /// The by-name resolvers ([`crate::library::LibraryManager::get_named_item_ids`])
    /// join a page's names against `CleanName` and then read nothing but the id,
    /// so materializing a full item row per name is pure waste: on a cast-heavy
    /// page that is hundreds of 72-column rows decoded and dropped. The default
    /// delegates to [`Self::get_item_list`], so every implementation keeps
    /// working; the concrete repository overrides it with a two-column
    /// projection of the same filter.
    async fn get_item_id_clean_names(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<(String, Option<String>)>, ServiceError> {
        Ok(self
            .get_item_list(filter)
            .await?
            .into_iter()
            .map(|row| (row.id, row.clean_name))
            .collect())
    }

    /// The "latest media" rows of a **tvshows, music or movies** library, or of
    /// a parent set with no collection type (**unknown**) — port of C#
    /// `BaseItemRepository.GetLatestItemList`.
    ///
    /// The four types answer differently (all v12):
    ///
    /// - **tvshows** (`GetLatestTvShowItems`) — ONE row for each of the newest
    ///   `filter.limit` series (by the newest row the filter matches, grouped
    ///   by `SeriesName`): the Episode, Season or Series card chosen from that
    ///   series' rows added within 24 hours of its newest one, a container the
    ///   filter's parental limits hide replaced by the episode, newest first.
    ///   The filter's `order_by` and `start_index` play no part;
    /// - **music** (v12) — the newest `filter.limit` `MusicAlbum` rows
    ///   themselves, ordered `DateCreated DESC, Id DESC`, scoped by the filter's
    ///   top parent ids — which reads no track at all — or, for an
    ///   ancestor-scoped caller, to the albums above a row the filter matches,
    ///   which is the one shape that still runs the caller's track query. The
    ///   filter's `order_by` is not used, and the rows need no further grouping;
    /// - **movies** (`GetLatestMovieItems`) — the rows the filter matches that
    ///   carry a presentation key, newest first (`DateCreated DESC, Id DESC`),
    ///   the first of each key, `filter.limit` of them. The filter's `order_by`
    ///   and `start_index` play no part, and the caller groups the rows;
    /// - **unknown** — the movies answer over the rows with no `SeriesName`
    ///   and the tvshows answer, `filter.limit` of each, merged by each row's
    ///   own `DateCreated` (then `Id`), newest first, and cut to
    ///   `filter.limit`. The caller groups the rows.
    ///
    /// Any other collection type returns an empty list, as the C# early exit
    /// does, and the caller uses [`get_item_list`](Self::get_item_list) for it.
    async fn get_latest_item_list(
        &self,
        filter: &InternalItemsQuery,
        collection_type: ferrofin_model::data::CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Reports whether an item with the given id has been persisted.
    async fn item_exists(&self, id: Uuid) -> Result<bool, ServiceError>;

    /// Returns the item rows whose `PrimaryVersionId` equals `primary_id`.
    ///
    /// The alternate versions of a version group point at the group's primary via
    /// this column; used to enumerate a group (e.g. to clear its links). The
    /// primary row itself is *not* included (its own `PrimaryVersionId` is null).
    /// The rows come in the order they were added, which the version menu keeps
    /// for versions that sort alike.
    async fn get_items_by_primary_version(
        &self,
        primary_id: Uuid,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Batch form of [`Self::get_items_by_primary_version`] for a page of
    /// primary ids, keyed by primary id; primaries with no alternates are
    /// absent. The default loops the single-item form; the concrete repository
    /// overrides it with one query.
    async fn get_items_by_primary_version_batch(
        &self,
        primary_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<BaseItemEntity>>, ServiceError> {
        let mut map = HashMap::new();
        for &id in primary_ids {
            let alternates = self.get_items_by_primary_version(id).await?;
            if !alternates.is_empty() {
                map.insert(id, alternates);
            }
        }
        Ok(map)
    }

    /// [`Self::get_items_by_primary_version_batch`] with, beside each row,
    /// whether some other row names it as its `PrimaryVersionId` — whether
    /// it has versions of its own — read in the same query, so a walk down
    /// a version group stops where nothing hangs below. The default reads
    /// the rows alone and flags every one (a walk then asks again for each).
    async fn get_items_by_primary_version_batch_flagged(
        &self,
        primary_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<(BaseItemEntity, bool)>>, ServiceError> {
        Ok(self
            .get_items_by_primary_version_batch(primary_ids)
            .await?
            .into_iter()
            .map(|(id, rows)| (id, rows.into_iter().map(|row| (row, true)).collect()))
            .collect())
    }

    /// The merged versions of `primary_id` — what
    /// `LibraryManager.GetLinkedAlternateVersions` lists and
    /// `DELETE /Videos/{id}/AlternateSources` splits: the children of its
    /// `LinkedAlternateVersion` (3) rows, and the rows that point at it
    /// (`PrimaryVersionId`) without being a local version of it — not owned
    /// by it (`OwnerId`, no `ExtraType`) and no `LocalAlternateVersion` (2)
    /// row under it (a merge Ferrofin modelled by the pointer alone). Never
    /// a local version: those are the scan's.
    ///
    /// The default reads the pointers alone (for stub/fake repositories).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn get_merged_version_ids(&self, primary_id: Uuid) -> Result<Vec<Uuid>, ServiceError> {
        let primary = primary_id.hyphenated().to_string();
        Ok(self
            .get_items_by_primary_version(primary_id)
            .await?
            .into_iter()
            .filter(|row| {
                row.extra_type.is_some()
                    || !row
                        .owner_id
                        .as_deref()
                        .is_some_and(|owner| owner.eq_ignore_ascii_case(&primary))
            })
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect())
    }

    /// Returns every `(item_id, value)` pair stored under `provider_key` in
    /// `BaseItemProviders`.
    ///
    /// Used to group items by an external id (e.g. `Tmdb`) when merging duplicate
    /// versions. The provider key is matched case-insensitively (Jellyfin stores a
    /// canonical casing like `Tmdb`, but callers pass it as a literal).
    async fn get_items_with_provider_id(
        &self,
        provider_key: &str,
    ) -> Result<Vec<(Uuid, String)>, ServiceError>;

    /// Gets the image rows attached to an item, ordered by image type then by
    /// their stored order within a type.
    ///
    /// Port of the read side of `BaseItemRepository` image persistence
    /// (`BaseItemImageInfos`): each row becomes an [`ItemImageInfo`] the API
    /// layer serves or projects into an `ImageInfo` DTO. An item with no images
    /// yields an empty vector.
    async fn get_image_infos(&self, item_id: Uuid) -> Result<Vec<ItemImageInfo>, ServiceError>;

    /// The image rows of several items in one read, keyed by item id, each
    /// item's rows in the [`get_image_infos`](Self::get_image_infos) order; an
    /// item without images is absent.
    ///
    /// The default reads one item at a time, so test doubles compile
    /// unchanged; the concrete repository overrides it with a batched read.
    async fn get_image_infos_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<ItemImageInfo>>, ServiceError> {
        let mut map = HashMap::new();
        for &id in item_ids {
            let images = self.get_image_infos(id).await?;
            if !images.is_empty() {
                map.insert(id, images);
            }
        }
        Ok(map)
    }

    /// [`Self::get_image_infos`] in the same read as what the item's owner
    /// decides about serving them. The default reads the rows alone: nothing
    /// oriented, no Live TV owner, so a repository that stores Live TV items
    /// must override it.
    ///
    /// # Errors
    ///
    /// [`ServiceError`] on a storage failure.
    async fn get_image_infos_to_serve(
        &self,
        item_id: Uuid,
    ) -> Result<crate::options::ItemImagesToServe, ServiceError> {
        Ok(crate::options::ItemImagesToServe {
            images: self.get_image_infos(item_id).await?,
            ..Default::default()
        })
    }

    /// Swaps the two `image_type` images at `index1` and `index2` for an item,
    /// reordering them.
    ///
    /// Port of `BaseItem.SwapImagesAsync`: exchanges the **contents** of the two
    /// image files (each row keeps its path), then clears the rows' cached
    /// dimensions and blur hash and re-reads their modified times from the
    /// files, so the image that was at `index1` is now served at `index2` and
    /// vice versa.
    ///
    /// Indices are `0`-based positions **within** the `image_type` group, in the
    /// same order [`get_image_infos`](Self::get_image_infos) returns. When either
    /// index is out of range the swap is a no-op (mirroring C#'s "nothing to do"
    /// when `GetImageInfo` returns `null`); so is a slot against itself, whose
    /// file copy onto itself would throw upstream.
    ///
    /// The files are the rows' paths expanded (`%MetadataPath%`,
    /// `%AppDataPath%`), as upstream's `info.Path` is.
    ///
    /// Returns whether the two files were swapped — the only case in which
    /// upstream reaches its repository save. A missing slot, or a non-local
    /// (remote) path on either side, is "nothing to do", and so is a Live TV
    /// item's file outside the internal metadata directory
    /// ([`live_tv_image_is_internal`](crate::options::live_tv_image_is_internal)).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] when a file cannot be exchanged (missing, not
    /// writable) — the rows and the other file are left as they were — or on a
    /// storage failure.
    async fn swap_item_images(
        &self,
        item_id: Uuid,
        image_type: ImageType,
        index1: i32,
        index2: i32,
    ) -> Result<bool, ServiceError>;

    /// Gets genres with their item counts.
    async fn get_genres(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets music genres with their item counts.
    async fn get_music_genres(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets studios with their item counts.
    async fn get_studios(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets artists with their item counts.
    async fn get_artists(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets album artists with their item counts.
    async fn get_album_artists(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets all artists with their item counts.
    async fn get_all_artists(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets all distinct music genre names.
    async fn get_music_genre_names(&self) -> Result<Vec<String>, ServiceError>;

    /// Gets all distinct studio names.
    async fn get_studio_names(&self) -> Result<Vec<String>, ServiceError>;

    /// Gets all distinct genre names.
    async fn get_genre_names(&self) -> Result<Vec<String>, ServiceError>;

    /// Gets all distinct artist names.
    async fn get_all_artist_names(&self) -> Result<Vec<String>, ServiceError>;

    /// Gets the distinct language codes of matching items' streams of a type.
    async fn get_media_stream_languages(
        &self,
        filter: &InternalItemsQuery,
        stream_type: MediaStreamType,
    ) -> Result<Vec<String>, ServiceError>;

    /// Gets the distinct language codes for several stream types at once, keyed
    /// by type. The default loops [`Self::get_media_stream_languages`]; the
    /// concrete repository overrides it to resolve the item set once and read
    /// every requested type in a single query (`Items/Filters2` asks for audio
    /// and subtitle together, which otherwise doubles the id-materialization).
    async fn get_media_stream_languages_by_type(
        &self,
        filter: &InternalItemsQuery,
        stream_types: &[MediaStreamType],
    ) -> Result<std::collections::HashMap<MediaStreamType, Vec<String>>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(stream_types.len());
        for &t in stream_types {
            map.insert(t, self.get_media_stream_languages(filter, t).await?);
        }
        Ok(map)
    }

    /// Gets aggregated legacy query-filter values for the matching items.
    async fn get_query_filters_legacy(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<QueryFiltersLegacy, ServiceError>;

    /// Gets just the distinct production years of the matching items,
    /// ascending — the one facet `/Years` needs.
    ///
    /// The default reads the whole legacy filter aggregate and throws three
    /// quarters of it away; an implementation that can answer the years alone
    /// should override this. See [`LibraryManager::get_distinct_years`].
    ///
    /// [`LibraryManager::get_distinct_years`]: crate::library::LibraryManager::get_distinct_years
    async fn get_distinct_years(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<i32>, ServiceError> {
        Ok(self.get_query_filters_legacy(filter).await?.years)
    }

    /// Gets the tag names of the matching items, one per clean value, in value
    /// order — the one facet `/Items/Filters2` needs from the legacy set. See
    /// [`LibraryManager::get_tag_names`].
    ///
    /// The default reads the whole legacy filter aggregate; an implementation
    /// that can answer the tags alone should override this.
    ///
    /// [`LibraryManager::get_tag_names`]: crate::library::LibraryManager::get_tag_names
    async fn get_tag_names(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError> {
        Ok(self.get_query_filters_legacy(filter).await?.tags)
    }

    /// Reports whether everything under `id` is played for the given user, as
    /// v12.4 `GetIsPlayed` (`Folder.IsPlayed`): with `recursive`, every
    /// non-folder, non-virtual descendant through the `AncestorIds` closure
    /// and `LinkedChildren`; without, every direct child. An item counts as
    /// played when any version of its version group is; nothing is
    /// access-filtered.
    async fn get_is_played(
        &self,
        user: &UserEntity,
        id: Uuid,
        recursive: bool,
    ) -> Result<bool, ServiceError>;

    /// Reads a playlist's linked members of `child_type` with the caller's
    /// playlist-access columns, in a **single** statement
    /// (`GET /Playlists/{id}/Items`): each distinct member row once, and the
    /// entries in link order as indexes into them.
    ///
    /// One round-trip is load-bearing: the previous shape took one reader-pool
    /// connection for the access check, another for the child-id list, and
    /// another for the detail fetch, so one request queued three times on a
    /// pool sized to the core count.
    async fn get_playlist_items_with_access(
        &self,
        playlist_id: Uuid,
        user_id: Uuid,
        child_type: i32,
    ) -> Result<PlaylistItemsWithAccess, ServiceError>;
}

fn _assert_object_safe_item_repository(_: &dyn ItemRepository) {}

/// A user's parental restrictions as SQL over `BaseItems`, for a statement the
/// item repository does not build: the Live TV guide reads its own cache, where
/// upstream's `LiveTvManager.GetPrograms` queries the programme items with
/// `new InternalItemsQuery(user)`. The predicate is the repository's own, so
/// the guide and `GET /Items` hide the same rows.
#[async_trait]
pub trait ParentalRestrictions: Send + Sync {
    /// `query` with the restrictions `SetUser` reads from its user's
    /// preferences (blocked unrated kinds, blocked and allowed tags) loaded,
    /// or `None` when it has no user or nothing restricts what that user sees.
    ///
    /// # Errors
    ///
    /// A failed read of the user's preferences.
    async fn resolve(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Option<InternalItemsQuery>, ServiceError>;

    /// Pushes the ` AND …` clauses that keep the `BaseItems` rows under
    /// `alias` a query from [`resolve`](Self::resolve) may list: its maximum
    /// rating, blocked unrated kinds and inherited tags.
    fn push_restrictions(&self, qb: &mut QueryBuilder<'_>, query: &InternalItemsQuery, alias: &str);
}

fn _assert_object_safe_parental_restrictions(_: &dyn ParentalRestrictions) {}

/// Writes item rows and their derived data.
///
/// Port of `IItemPersistenceService`. The C# `BaseItem` arguments become
/// [`BaseItemEntity`] rows; every method is `async` since it touches storage.
#[async_trait]
pub trait ItemPersistenceService: Send + Sync {
    /// How many bytes of text an index of the database can hold in one entry; an item
    /// with more in one is not saved. `None`, the default, where any length fits.
    fn indexed_text_limit(&self) -> Option<usize> {
        None
    }

    /// Deletes the items with the given ids and everything under them —
    /// their `ParentId` descendants and the extras they own (`OwnerId`),
    /// recursively — in one transaction, first clearing every
    /// `LinkedChildren` row (playlist and collection membership) that names
    /// any of them: upstream's `ItemPersistenceService.DeleteItem`. Either
    /// all of it is deleted or none of it. Returns the ids deleted (ids with
    /// no stored row, and the placeholder row, are not).
    /// User data is retained on the placeholder, with a retention timestamp,
    /// before any media row is deleted; duplicate history keys are resolved
    /// across the whole deletion set.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure; nothing is deleted
    /// then.
    async fn delete_items(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError>;

    /// The rows [`Self::delete_items`] of `ids` would delete — the same
    /// closure (the items, their `ParentId` descendants and the extras they
    /// own, recursively) — each in full, read without deleting anything, in
    /// discovery order (a row's descendants come after it). Ids with no
    /// stored row are left out.
    ///
    /// A delete reads it first: it cleans each deleted row's metadata and
    /// extracted data, which needs the rows' paths and kinds.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn deletion_closure(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// The ids of [`Self::deletion_closure`]'s rows, in the same order,
    /// without reading the rows: a caller that cleans a large deletion (a
    /// removed library) reads the rows a batch at a time.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn deletion_closure_ids(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        Ok(self
            .deletion_closure(ids)
            .await?
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect())
    }

    /// Persists (inserts or updates) the given item rows.
    ///
    /// An update stamps `DateLastSaved` with the save time
    /// (`LibraryManager.UpdateItemsAsync`); an insert keeps the row's own value
    /// (`NULL` for a new item — `CreateItems` never stamps it).
    async fn save_items(&self, items: &[BaseItemEntity]) -> Result<(), ServiceError>;

    /// Persists item rows rebuilt from disk by the library scan, preserving the
    /// columns the scanner does not own on already-stored rows:
    ///
    /// - `PrimaryVersionId` — merge-versions links; a scanned entity always
    ///   carries `None`, and a plain [`save_items`](Self::save_items) upsert
    ///   would erase every merged alternate version on each scan.
    /// - `DateCreated` — the item's first-import timestamp; re-stamping it with
    ///   the scan time breaks "date added" ordering.
    /// - `DateLastRefreshed`, `DateLastMediaAdded`, `DateModified`, `Size` —
    ///   set but never cleared, so a row the scan could not read or a path it
    ///   could not stat keeps them.
    /// - on a locked row, the user-editable metadata columns and `Data`.
    ///
    /// Like [`save_items`](Self::save_items), an update stamps `DateLastSaved`.
    ///
    /// The default delegates to [`save_items`](Self::save_items) (for stub/fake
    /// services); the real service uses a scan-specific upsert.
    async fn save_scanned_items(&self, items: &[BaseItemEntity]) -> Result<(), ServiceError> {
        self.save_items(items).await
    }

    /// [`save_scanned_items`](Self::save_scanned_items), except that each
    /// row's own `DateCreated` replaces the stored one (a `NULL` still keeps
    /// it): the save of a stored file whose modification time drifted under
    /// "Use file creation date", which upstream re-dates to the file's
    /// creation time (`MetadataService.BeforeSaveInternal`). Every other
    /// guard of the scan save holds.
    ///
    /// The default delegates to [`save_items`](Self::save_items) (for
    /// stub/fake services).
    async fn save_scanned_items_with_date_created(
        &self,
        items: &[BaseItemEntity],
    ) -> Result<(), ServiceError> {
        self.save_items(items).await
    }

    /// Re-points a series' children at `key` after the series'
    /// `PresentationUniqueKey` changed — C# `SeriesMetadataService.
    /// UpdateSeriesChildrenInfoAsync` (v12.0), which syncs every season and
    /// episode against the series at the end of its refresh: with automatic
    /// series grouping the key is derived from the provider ids and the owning
    /// libraries, so it moves once a provider id lands, and a child left with
    /// the old `SeriesPresentationUniqueKey` stays hidden until a later scan.
    ///
    /// Rows are matched by `SeriesId`, never by the old key — the old key can
    /// be shared by every library holding the series, and matching on it would
    /// drag the other libraries' children along. Every matching row's
    /// `SeriesPresentationUniqueKey` becomes `key`; a `Season` with an
    /// `IndexNumber` also gets `PresentationUniqueKey = key + "-" + index:000`
    /// (`Season.CreatePresentationUniqueKey`). Returns the rows changed. The
    /// default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn repoint_series_children(
        &self,
        series_id: Uuid,
        key: &str,
    ) -> Result<u64, ServiceError> {
        let _ = (series_id, key);
        Ok(0)
    }

    /// Sets (or clears, with `None`) an item's `PrimaryVersionId` merge link
    /// without touching any other column.
    ///
    /// Merge/split write through this instead of a full-row save: they load
    /// rows only to decide the linkage, and saving those loaded copies back
    /// wholesale would revert every other column to its load-time value if a
    /// scan, metadata refresh, or user edit landed in between.
    async fn set_primary_version_id(
        &self,
        item_id: Uuid,
        primary_version_id: Option<Uuid>,
    ) -> Result<(), ServiceError>;

    /// Writes each primary video's local alternate versions — the files the
    /// resolver grouped with it (`Video.LocalAlternateVersions`), as stored
    /// ids in the resolver's order — the way upstream's save of a video does
    /// (`ItemPersistenceService.SaveItems`, `ItemPersistenceService.cs:651-780`).
    /// Per [`LocalVersionGroup`]:
    ///
    /// - each listed version gets a `LinkedChildren` row under the primary
    ///   (`ChildType` 2, `LocalAlternateVersion`), first and in order; the
    ///   pair's linked (3) row gives way to it (local outranks linked within
    ///   the primary's own list, `:688-692`). A video is never its own
    ///   version, and a version not stored is skipped (`:705-714`);
    /// - each listed version whose `PrimaryVersionId` is not the primary is
    ///   pointed at it (`PrimaryVersionId`, and `PresentationUniqueKey` = the
    ///   primary's "N" id) — except the one the primary itself points at
    ///   (`:731`);
    /// - a version row of the primary the scanner made and no longer lists
    ///   goes: its child is owned by the primary (`OwnerId`, no `ExtraType`)
    ///   while the group is known, or is in `released`. Upstream also
    ///   deletes such an owned child (`:758-781`); here the row stays for the
    ///   scan's prune to judge (owner decision D9b). A released child still
    ///   pointing at the primary and no longer owned by it points at nothing
    ///   again. Every other version row (a merge's) is left alone, and rows
    ///   under other parents are never touched.
    ///
    /// Reads the groups in batches, and writes — targeted columns and the
    /// primaries' version rows only — just for the groups that differ. The
    /// default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure; nothing is written
    /// then.
    async fn sync_local_versions(&self, groups: &[LocalVersionGroup]) -> Result<(), ServiceError> {
        let _ = groups;
        Ok(())
    }

    /// Writes what a refresh read of playlists' local files: each one's
    /// ownership row when it has none — owned by nobody and open to
    /// everyone, as `PlaylistResolver` creates a playlist the library scan
    /// resolved — and
    /// the members and shares its local reader found, when it ran
    /// ([`ScannedPlaylist::members`], [`ScannedPlaylist::shares`]), with the
    /// `Data` copy of the shares.
    ///
    /// The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn sync_scanned_playlists(
        &self,
        playlists: &[ScannedPlaylist],
    ) -> Result<(), ServiceError> {
        let _ = playlists;
        Ok(())
    }

    /// The entries of `playlist`'s file that named no stored item when it was
    /// read (gl-2290), in order, each with the number of members in front of
    /// it.
    ///
    /// The default is empty (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn missing_playlist_entries(
        &self,
        playlist: Uuid,
    ) -> Result<Vec<(usize, PlaylistMember)>, ServiceError> {
        let _ = playlist;
        Ok(Vec::new())
    }

    /// Makes members of the
    /// [`missing_playlist_entries`](Self::missing_playlist_entries) that name
    /// a stored item by now, each in its place: those among `found`, an entry
    /// beside the path to look it up by. Returns whether the playlist got any;
    /// it is then saved as of `saved`, unless it was saved since.
    ///
    /// The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn add_missing_playlist_entries(
        &self,
        playlist: Uuid,
        found: &[(PlaylistMember, Option<String>)],
        saved: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, ServiceError> {
        let _ = (playlist, found, saved);
        Ok(false)
    }

    /// `playlist`'s owner and shares from its permission rows, the source of
    /// truth once it has a `FerrofinPlaylists` row; `None` without one, when
    /// its `Data` is the only record.
    ///
    /// The default is `None` (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn playlist_ownership(
        &self,
        playlist: Uuid,
    ) -> Result<Option<PlaylistOwnership>, ServiceError> {
        let _ = playlist;
        Ok(None)
    }

    /// Joins the members a box set's `collection.xml` names to its links, as
    /// `BoxSetMetadataService.MergeData` merges a box set outside the data
    /// directory and the save writes them: the file's entries first, in file
    /// order, each resolved as a playlist entry is ([`PlaylistMember`]: its
    /// path, else its id) and dropped when it names no stored item, then the
    /// links already stored that the file does not name, each child once, as
    /// manual links. Returns whether the links changed.
    ///
    /// The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure; nothing is written
    /// then.
    async fn merge_box_set_members(
        &self,
        box_set: Uuid,
        members: &[PlaylistMember],
    ) -> Result<bool, ServiceError> {
        let _ = (box_set, members);
        Ok(false)
    }

    /// Copies each owner video's metadata onto the videos it owns, as a save
    /// (or refresh) of the owner does upstream, and returns how many owned
    /// rows were written.
    ///
    /// - With `versions`, its local alternate versions (`OwnerId` =
    ///   `PrimaryVersionId` = the owner, no `ExtraType`) take its overview,
    ///   production year, premiere date, community rating, official rating,
    ///   genres, provider ids and images — `Video.UpdateToRepositoryAsync`
    ///   (`Video.cs:704-726`), run on every save of the primary.
    /// - With `parts`, its stacked parts (owned, no `ExtraType`, no
    ///   `PrimaryVersionId`) take its title metadata — genres, studios,
    ///   production locations, community and critic rating, overview,
    ///   official and custom rating, and the year and premiere date it has —
    ///   the `copyTitleMetadata` every refresh of a primary runs for each part
    ///   (`Video.RefreshedOwnedItems` → `BaseItem.RefreshMetadataForOwnedItem`,
    ///   `BaseItem.cs:2805-2858`).
    ///
    /// Each written row's parental score follows the ratings it was given
    /// (`BaseItem.OnMetadataChanged`, run by every save). Only a row that
    /// differs is written, so a call over owners whose owned rows already
    /// match writes nothing. The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn copy_metadata_to_owned_videos(
        &self,
        owner_ids: &[Uuid],
        versions: bool,
        parts: bool,
    ) -> Result<usize, ServiceError> {
        let _ = (owner_ids, versions, parts);
        Ok(0)
    }

    /// Gives the extras of each refreshed owner what its refresh gives them
    /// upstream (`BaseItem.RefreshExtras`), and returns how many extras were
    /// written. An owner's extras are those it owns (`OwnerId`, with an
    /// `ExtraType`) and those its local alternate versions own, all of which
    /// its primary maintains (`Video.GetOwnedVersionIds`) and whose metadata
    /// they take; an alternate version linked rather than local refreshes no
    /// extras (`Video.RefreshedOwnedItems`).
    ///
    /// - When a refresh of the group [`changed`](OwnerExtrasRefresh::changed)
    ///   its extras or ran in full, or found fewer than are stored (one is
    ///   gone), every extra takes the title metadata: genres, studios,
    ///   production locations, community and critic rating, overview,
    ///   official and custom rating, and the year and premiere date the owner
    ///   has (`RefreshMetadataForOwnedItem`'s `copyTitleMetadata`).
    /// - Otherwise each takes only the owner's year and premiere date
    ///   (`InheritDatesFromOwner`), which an owner often learns after its
    ///   extras were created.
    /// - An extra the refresh lists as [`titled`](OwnerExtrasRefresh::titled)
    ///   takes nothing: its saved row is the owner's title metadata with its
    ///   own readers' values merged on.
    ///
    /// Each written row's parental score follows the ratings it was given,
    /// and its genre and studio links follow its genres and studios. Only a
    /// row that differs is written, so a quiet rescan writes nothing. The
    /// default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn copy_owner_metadata_to_extras(
        &self,
        refreshes: &[OwnerExtrasRefresh],
    ) -> Result<usize, ServiceError> {
        let _ = refreshes;
        Ok(0)
    }

    /// Points an item's `ParentId` at `parent_id` without touching any other
    /// column, and without a write at all when it already does.
    ///
    /// The library tree's self-healing reads use this to re-parent a
    /// `CollectionFolder` row created before the `UserRootFolder` existed: a
    /// full-row save would revert columns a scan or edit changed in between,
    /// and an unconditional `UPDATE` would take the writer lock on every
    /// `GET /Library/VirtualFolders`.
    async fn set_parent_id(&self, item_id: Uuid, parent_id: Uuid) -> Result<(), ServiceError>;

    /// Merges `fields` into the `Data` JSON of item `item_id`, keeping every
    /// other key — `Data` carries `CollectionType`, `PhysicalFolderIds`,
    /// `PhysicalLocationsList` and the rest on a `CollectionFolder`. Writes
    /// nothing when every field already holds its value, or when there is no
    /// such row.
    ///
    /// The default (a stub/fake service) writes nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn merge_data_fields(
        &self,
        item_id: Uuid,
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), ServiceError> {
        let _ = (item_id, fields);
        Ok(())
    }

    /// Records a library folder's collection type (`movies`, `tvshows`, …) in
    /// the row's `Data` blob, leaving every other column and every other key in
    /// the blob alone — a no-op when the value is already there.
    ///
    /// `Data.CollectionType` is where Jellyfin keeps a `CollectionFolder`'s
    /// type, and `DtoService` emits it for every `IHasCollectionType` item on
    /// every endpoint (DtoService.cs:1061-1064). It is therefore the row's job
    /// to carry it: reading the on-disk `<type>.collection` marker is not
    /// available to the DTO projection, and a per-handler backfill leaves the
    /// other endpoints (`/Library/MediaFolders`, `/Items`, `/Items/{id}`,
    /// `/Items/{id}/Ancestors`) reporting a null type.
    ///
    /// Column-scoped like [`set_parent_id`](Self::set_parent_id) and for the
    /// same reason: the callers hold no full row, so a whole-row save would
    /// revert whatever a scan or edit changed in between.
    async fn set_collection_type(
        &self,
        item_id: Uuid,
        collection_type: &str,
    ) -> Result<(), ServiceError>;

    /// Replaces an item's `ItemValues` links (genres/studios/tags) with `values`,
    /// each a `(type discriminant, display value)` pair. Get-or-creates the shared
    /// `ItemValues` row per (type, value) and rewrites this item's `ItemValuesMap`
    /// — which is what the genre/studio/tag *filters* (e.g. "More Like This") query.
    async fn save_item_values(
        &self,
        item_id: Uuid,
        values: &[(i32, String)],
    ) -> Result<(), ServiceError>;

    /// [`save_item_values`](Self::save_item_values) for several items, in one
    /// write where the store can: the Live TV guide mirror rewrites the genres
    /// of thousands of airings on a first import, and one transaction each
    /// holds the single writer for every one of them.
    ///
    /// All or nothing per call where the store batches: a failure leaves none
    /// of `items` written. The default writes the items one at a time.
    async fn save_item_values_for_items(
        &self,
        items: &[(Uuid, Vec<(i32, String)>)],
    ) -> Result<(), ServiceError> {
        for (item_id, values) in items {
            self.save_item_values(*item_id, values).await?;
        }
        Ok(())
    }

    /// Whether an item row with this id exists (used to self-heal a library's
    /// `CollectionFolder` row before parenting scanned children to it).
    async fn item_exists(&self, id: Uuid) -> Result<bool, ServiceError>;

    /// The stored `Path` of the item row with this id, its virtual-path tokens
    /// expanded: `None` when there is no such row, `Some(None)` when the row
    /// has no path. One read, for a caller
    /// that needs both answers (the user root's provisioning). The default
    /// asks [`item_exists`](Self::item_exists) and knows no path.
    async fn item_path(&self, id: Uuid) -> Result<Option<Option<String>>, ServiceError> {
        Ok(self.item_exists(id).await?.then_some(None))
    }

    /// Get-or-create the by-name item row for `(kind, name)`, returning its id.
    ///
    /// The write half of C# `LibraryManager.CreateItemByName<T>`
    /// (`LibraryManager.cs:1289`), which backs `GetGenre`/`GetMusicGenre`/
    /// `GetStudio`/`GetArtist`. Those are not read-only lookups upstream: a
    /// `GET /MusicGenres/{anything}` materializes the row as a side effect,
    /// which is why Jellyfin never 404s one.
    ///
    /// `path` is the item's metadata path (`<T>.GetPath(name)`), persisted on
    /// the row, and `date_created`/`date_modified` the new row's dates (the
    /// C# takes them from the directory it just made: `CreationTimeUtc`,
    /// `LastWriteTimeUtc`). An existing row under **any** id (matched on `Type` +
    /// `CleanName`) wins and is returned untouched — laying a second row beside
    /// an adopted Jellyfin row, or beside one a scan already made, is the
    /// duplicate-identity trap the by-name browses (which join on `CleanName`)
    /// would then list twice.
    ///
    /// The default returns [`None`] — a service with no by-name provisioning,
    /// which leaves the caller's own lookup behaviour unchanged.
    async fn ensure_by_name_item(
        &self,
        kind: ferrofin_model::data::BaseItemKind,
        name: &str,
        path: &str,
        date_created: chrono::DateTime<chrono::Utc>,
        date_modified: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<Uuid>, ServiceError> {
        let _ = (kind, name, path, date_created, date_modified);
        Ok(None)
    }

    /// The id of the by-name item row for `(kind, name)`, or [`None`] when
    /// there is none yet: the lookup of
    /// [`ensure_by_name_item`](Self::ensure_by_name_item), with its match
    /// (`Type` + `CleanName`, any id), and no write.
    ///
    /// `CreateItemByName<T>` looks first because it makes the metadata
    /// directory of a new item before its row, and none for an existing item.
    /// The default finds nothing.
    async fn by_name_item_id(
        &self,
        kind: ferrofin_model::data::BaseItemKind,
        name: &str,
    ) -> Result<Option<Uuid>, ServiceError> {
        let _ = (kind, name);
        Ok(None)
    }

    /// The `(id, name)` of every by-name row of `kind` whose `Path` is `NULL`.
    ///
    /// Jellyfin's by-name rows always carry their metadata path and `DtoService`
    /// emits it unconditionally; an older version's rows, and those of a
    /// database whose ids are not Jellyfin's, were written without one.
    /// Paired with [`set_item_path`](Self::set_item_path) for a one-time
    /// backfill. The default returns nothing (no rows to fix).
    async fn by_name_rows_without_path(
        &self,
        kind: ferrofin_model::data::BaseItemKind,
    ) -> Result<Vec<(Uuid, String)>, ServiceError> {
        let _ = kind;
        Ok(Vec::new())
    }

    /// Sets one item row's `Path`. The default is a no-op.
    async fn set_item_path(&self, id: Uuid, path: &str) -> Result<(), ServiceError> {
        let _ = (id, path);
        Ok(())
    }

    /// Replaces an item's ancestor-closure rows (`AncestorIds`) — the recursive
    /// `ParentId` chain up to and including the library's `CollectionFolder`.
    ///
    /// `save_items` writes only the item row (its `ParentId`/`TopParentId`); the
    /// recursive item query (`?ParentId=<library>&Recursive=true`) joins the
    /// `AncestorIds` closure table, so a scanned item appears in the library
    /// listing only once its ancestors are registered here.
    async fn set_ancestors(&self, item_id: Uuid, ancestor_ids: &[Uuid])
    -> Result<(), ServiceError>;

    /// Makes each item's `AncestorIds` rows its stored `ParentId` chain up to
    /// the root: adds the missing rows and removes the rest, skipping a parent
    /// with no row. The ancestor half of upstream's save
    /// (`ItemPersistenceService.UpdateOrInsertItems`), which writes
    /// `GetAncestorIds()`: the parents alone for an item outside every
    /// library. Only for such items: an item inside a library also descends
    /// from its `CollectionFolder`, a row this removes; write those with
    /// [`set_ancestors`](Self::set_ancestors).
    ///
    /// The default is a no-op.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn set_parent_ancestors(&self, item_ids: &[Uuid]) -> Result<(), ServiceError> {
        let _ = item_ids;
        Ok(())
    }

    /// Replaces the item's stored image rows (`BaseItemImageInfos`) with
    /// `images` — the write path the library scan uses to persist discovered
    /// artwork (posters/backdrops/…) so the image routes can serve it. Port of
    /// `ItemPersistenceService.SaveImagesAsync`, which takes the images from
    /// the domain item instead.
    ///
    /// The default is a no-op (for stub/fake services). The real service keeps
    /// identical rows, updates changed image metadata, inserts new images and
    /// deletes only images absent from the supplied set. A stored row is
    /// matched by its path expanded (`%MetadataPath%`, as every read hands it
    /// out), and an adopted row so matched keeps its stored form.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn save_item_images(
        &self,
        item_id: Uuid,
        images: &[ItemImageInfo],
    ) -> Result<(), ServiceError> {
        let _ = (item_id, images);
        Ok(())
    }

    /// [`Self::save_item_images`], but only while the item's images are still
    /// exactly `expected`, as [`Self::scan_stored_links`] lists them: the same
    /// number, in the same order, each with the same path, type, date, width,
    /// height and blurhash. The comparison and the write are one step, so an
    /// image stored since that read is never deleted. Returns whether the
    /// images were saved; `false` changes nothing. Callers read again and retry
    /// on `false`, so rows nobody changed must compare equal to that read.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn save_item_images_if_unchanged(
        &self,
        item_id: Uuid,
        expected: &[ItemImageInfo],
        images: &[ItemImageInfo],
    ) -> Result<bool, ServiceError>;

    /// Adds `image` to the item only while it has no image of that type,
    /// leaving every other row alone: upstream's `if (!item.HasImage(type))
    /// item.SetImage(image, 0)`, decided by the write itself so an image
    /// stored meanwhile is never replaced. Returns whether it was added.
    ///
    /// The default adds nothing (stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn add_item_image_if_absent(
        &self,
        item_id: Uuid,
        image: &ItemImageInfo,
    ) -> Result<bool, ServiceError> {
        let _ = (item_id, image);
        Ok(false)
    }

    /// [`Self::save_item_images`] for many items, each with its own image
    /// list. The real service writes a chunk of items per transaction, for a
    /// caller that writes thousands at once (a guide refresh's programmes);
    /// the default writes them one at a time.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn save_items_images(
        &self,
        items: &[(Uuid, Vec<ItemImageInfo>)],
    ) -> Result<(), ServiceError> {
        for (item_id, images) in items {
            self.save_item_images(*item_id, images).await?;
        }
        Ok(())
    }

    /// The stored dimensions/blurhash of every image row attached to
    /// `item_ids`, read in one batch, with each row's item and type, so a
    /// caller can also tell whether an item's rows already match what it
    /// would write.
    ///
    /// This is the read half of C#'s `LibraryManager.ImageNeedsRefresh`: an
    /// image whose stored `Width`/`Height`/`BlurHash` are already filled and
    /// whose stored `DateModified` still matches the file's mtime is *not*
    /// refreshed, so upstream never re-decodes an unchanged poster. Ferrofin
    /// holds its image rows in the database rather than on an in-memory
    /// `BaseItem`, so the scan reads them back in batches — one stored-row
    /// window of its plan at a time, and its albums' once for their covers —
    /// never once per item.
    ///
    /// The default returns nothing (stub/fake services), which is safe: a
    /// caller that finds no stored metadata simply recomputes.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn image_metadata_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Vec<StoredImageMetadata>, ServiceError> {
        let _ = item_ids;
        Ok(Vec::new())
    }

    /// What the library scan's change detection compares a rescan of each of
    /// `item_ids` against, besides its `BaseItems` row: its image rows, its
    /// ancestor closure, the external subtitle/audio files its stored
    /// streams came from, its embedded pictures, and its locked metadata fields (which the scan's
    /// merge must honour). Read one window of the plan at a time.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then treats every item as changed and
    /// every lockable field as locked. An
    /// item with no rows of a kind simply has an empty list.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn scan_stored_links(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Option<HashMap<Uuid, StoredItemLinks>>, ServiceError> {
        let _ = item_ids;
        Ok(None)
    }

    /// The stored items whose `Path` is exactly one of `paths` — a batched
    /// `LibraryManager.FindByPath`, which the library monitor asks for each
    /// changed path and each folder above it to find the nearest existing
    /// item (`FileRefresher.GetAffectedBaseItem`).
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then refreshes the changed paths
    /// themselves.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn items_at_paths(
        &self,
        paths: &[String],
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        let _ = paths;
        Ok(None)
    }

    /// The stored seasons with no path (no folder of their own) whose
    /// `ParentId` is one of `series_ids` — the seasons a series' episodes
    /// with no season folder are grouped into, which the library scan keeps
    /// by series and number (`SeriesMetadataService.CreateSeasonsAsync`).
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then plans each season's derived id.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn pathless_seasons(
        &self,
        series_ids: &[Uuid],
    ) -> Result<Option<Vec<PathlessSeasonRow>>, ServiceError> {
        let _ = series_ids;
        Ok(None)
    }

    /// The `TopParentId`s the items of `library` (a `CollectionFolder` id)
    /// carry: the folders of its locations its `PhysicalFolderIds` names,
    /// which is what Jellyfin and Ferrofin write (`BaseItem.GetTopParent`:
    /// the item's ancestor directly under the `AggregateFolder`), and the
    /// library itself, which rows an older Ferrofin scan wrote carry until a
    /// scan saves them. The library id comes first.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then scopes the library by its own id.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn library_top_parents(&self, library: Uuid) -> Result<Option<Vec<Uuid>>, ServiceError> {
        let _ = library;
        Ok(None)
    }

    /// The stored items whose `TopParentId` is one of `top_parent_ids` (a
    /// library's, [`library_top_parents`](Self::library_top_parents)) that a
    /// library scan's pruning weighs: every one of them but an owned
    /// non-extra (a part or a version stored under its owner); an unowned
    /// alternate version is weighed too (Jellyfin 12.1's
    /// `IncludeAlternateVersions` validation read). Only the columns the
    /// pruning needs, unordered.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then reads the library through the item
    /// repository.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn library_items(
        &self,
        top_parent_ids: &[Uuid],
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        let _ = top_parent_ids;
        Ok(None)
    }

    /// The stored items whose `TopParentId` is one of `top_parent_ids` (a
    /// library's, [`library_top_parents`](Self::library_top_parents)) that a
    /// path-scoped scan's pruning weighs: those whose `Path` is one of
    /// `roots` or lies under one (component-wise), and the path-less ones (a
    /// virtual season) whose parent is one of those — less the rows
    /// [`library_items`](Self::library_items) leaves out, so both prunes
    /// weigh the same rows. Read by path and parent — never every row of the
    /// library.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then reads the whole library as a
    /// library scan does.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn items_in_scope(
        &self,
        top_parent_ids: &[Uuid],
        roots: &[String],
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        let _ = (top_parent_ids, roots);
        Ok(None)
    }

    /// The stored rows whose `ParentId` or `OwnerId` is one of `parents`:
    /// what deleting those rows would take with them — the `ParentId`
    /// cascade, and the extras `delete_items` removes with their owner. The
    /// pruning reads them to keep a row that still has a child it keeps.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the pruning then removes nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn child_links(
        &self,
        parents: &[Uuid],
    ) -> Result<Option<Vec<ItemChildLink>>, ServiceError> {
        let _ = parents;
        Ok(None)
    }

    /// The paths of every stored row in the local groups the items at
    /// `paths` belong to: a primary video, its stacked parts and local
    /// alternate versions, and theirs — the rows linked by `OwnerId` that are
    /// no extra (an extra has an `ExtraType`), followed up from each item to
    /// its group's primary and down from there. A path-scoped scan widens a
    /// changed file to its whole group with it, as the full scan's walk plans
    /// a group whole.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the scan then scans the paths themselves.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn local_group_paths(
        &self,
        paths: &[String],
    ) -> Result<Option<Vec<String>>, ServiceError> {
        let _ = paths;
        Ok(None)
    }

    /// Takes the stacked parts and local alternate versions `ids` out of
    /// their groups — `OwnerId` and `PrimaryVersionId` cleared, the
    /// presentation key their own id again, the `LinkedChildren` rows that
    /// list them as a local version (`ChildType` 2) gone — so deleting their
    /// owner no longer takes them with it, and the next scan groups them
    /// afresh. In one transaction; each released row is announced as
    /// updated (`ItemUpdated`), as a save is. Returns whether it did: `false` (the
    /// default, for stub/fake services) when the service cannot, and the
    /// caller must then not delete their owner.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure; nothing is written
    /// then.
    async fn release_owned_versions(&self, ids: &[Uuid]) -> Result<bool, ServiceError> {
        let _ = ids;
        Ok(false)
    }

    /// Every library (`CollectionFolder` row) with its media locations — the
    /// `PhysicalLocationsList` of its `Data`, as stored — and the scanner
    /// generation whose full scan last went over every stored row of it
    /// ([`Self::record_library_scanned`]). The default (stub/fake services)
    /// knows no library.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn library_locations(&self) -> Result<Vec<LibraryLocations>, ServiceError> {
        Ok(Vec::new())
    }

    /// Records that a full scan of `library` by scanner generation
    /// `generation` ran to its end and skipped none of its stored rows
    /// (Ferrofin's own bookkeeping, `FerrofinMeta`). The default (stub/fake
    /// services) records nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn record_library_scanned(
        &self,
        library: Uuid,
        generation: &str,
    ) -> Result<(), ServiceError> {
        let _ = (library, generation);
        Ok(())
    }

    /// Has PostgreSQL gather statistics on all of Ferrofin's tables; nothing on
    /// SQLite. The default (stub/fake services) does nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Db`] when PostgreSQL cannot.
    async fn gather_statistics(&self) -> Result<(), ServiceError> {
        Ok(())
    }

    /// A video's version rows — the `LinkedChildren` rows under `primary`
    /// of `ChildType` 2 (`LocalAlternateVersion`) and 3
    /// (`LinkedAlternateVersion`) — as `(child id, child type)`, each type in
    /// `SortOrder` (`LinkedChildrenService.GetLinkedChildrenIds`, which
    /// upstream's `GetLocalAlternateVersionIds` / `GetLinkedAlternateVersions`
    /// read). The default (stub/fake services) knows none.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn version_links(&self, primary: Uuid) -> Result<Vec<(Uuid, i32)>, ServiceError> {
        let _ = primary;
        Ok(Vec::new())
    }

    /// Promotes one of a deleted primary video's versions in its place —
    /// the writes `LibraryManager.DeleteItem` makes before it deletes a
    /// primary (`LibraryManager.cs:461-537`), in one transaction:
    ///
    /// - the new primary is no version and owned by nothing any more
    ///   (`PrimaryVersionId` and `OwnerId` cleared, its presentation key its
    ///   own "N" id, `SetPrimaryVersionId(null)`), and its `Data`
    ///   `LocalAlternateVersions` is [`VersionPromotion::local_versions`];
    /// - the old primary's version rows (`ChildType` 2 and 3) move under it,
    ///   in their order, except the one naming itself — what its save writes
    ///   from the `LocalAlternateVersions` / `LinkedAlternateVersions` it took
    ///   over;
    /// - every other version points at it (`PrimaryVersionId`, presentation
    ///   key), and is owned by it when it is a local version, by nothing
    ///   otherwise.
    ///
    /// So deleting the old primary, which follows `OwnerId`, no longer takes
    /// them. Each written row has its `DateLastSaved` stamped and is announced
    /// as updated (`ItemUpdated`). The default (stub/fake services) writes
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure; nothing is written
    /// then.
    async fn promote_version(&self, promotion: &VersionPromotion) -> Result<(), ServiceError> {
        let _ = promotion;
        Ok(())
    }

    /// Takes a deleted version out of its primary's lists — what
    /// `LibraryManager.DeleteItem` does before deleting an alternate version
    /// (`LibraryManager.cs:539-552`): the primary's `LinkedAlternateVersion`
    /// row for it goes, the primary's other version rows are numbered from 0
    /// again, as its save writes them, and `version_path` goes from the
    /// primary's `Data` `LocalAlternateVersions` (compared ignoring case). The
    /// default (stub/fake services) writes nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn drop_version(
        &self,
        primary: Uuid,
        version: Uuid,
        version_path: Option<&str>,
    ) -> Result<(), ServiceError> {
        let _ = (primary, version, version_path);
        Ok(())
    }

    /// Moves each stored item of `moves` to its new id and type — the row
    /// and every row that references it (user data, links, streams, images,
    /// …) — so what is keyed to the old id follows the item: what a scan asks
    /// when a file's item kind changed and its id with it (owner decisions D4
    /// and D9b). A move whose old id is not stored, or whose new one already
    /// is, is skipped — unless `from` is `to`: then the stored item stays
    /// where it is and only its [`ItemRekey::merged`] rows fold into it.
    /// After the move each merged row folds into the item: its user data (a
    /// row the item already has for the same user and key kept by the later
    /// `LastPlayedDate`, then the higher `PlayCount`), its playlist and
    /// collection entries and every other row's reference to it follow, and
    /// the row is deleted. Each user's user-data rows of the item then take
    /// the values of the row its DTO reads, so the list filters agree with
    /// it. Returns the moves made.
    ///
    /// The default (a stub/fake service) moves nothing; the scan then plans
    /// the item anew and the old row is pruned.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure; nothing is moved then.
    async fn rekey_items(&self, moves: &[ItemRekey]) -> Result<Vec<ItemRekey>, ServiceError> {
        let _ = moves;
        Ok(Vec::new())
    }

    /// What users made of each stored item of `ids` — its user data and the
    /// playlists and collections that link it — for choosing which of
    /// several rows standing for one item to keep
    /// ([`ItemUserWeight::keep_rank`]). An id not stored is left out.
    ///
    /// `Ok(None)` means the service cannot answer (the default, for
    /// stub/fake services); the rows are then ranked by id alone.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn item_user_weights(
        &self,
        ids: &[Uuid],
    ) -> Result<Option<Vec<ItemUserWeight>>, ServiceError> {
        let _ = ids;
        Ok(None)
    }

    /// Writes only the file facts of a scanned item whose stored row could
    /// not be read — its `Path`, `ParentId`, `TopParentId` and, when the
    /// stat has them, `DateModified` and `Size` — and only when one of them
    /// differs from what is stored (stamping `DateLastSaved` then). Every
    /// other column keeps its stored value, except that `date_if_changed`,
    /// when given, becomes `DateCreated` if the new `DateModified` differs
    /// from the stored one by more than a second (an unset one included) —
    /// `MetadataService.BeforeSaveInternal`'s re-date of a changed file,
    /// judged on the row itself since it cannot be read. Returns whether the
    /// row was written.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn update_file_facts(
        &self,
        item: &BaseItemEntity,
        date_if_changed: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool, ServiceError> {
        let _ = (item, date_if_changed);
        Ok(false)
    }

    /// Writes an existing row's `RunTimeTicks` — the cumulative runtime of a
    /// music album or artist — when it differs, with the `DateLastSaved`
    /// stamp every save carries (the DTO `Etag` hashes it), and nothing else.
    /// An update, never an insert: a row deleted meanwhile stays deleted, and
    /// the other columns keep whatever a concurrent refresh wrote. Returns
    /// whether the row was written.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn update_run_time_ticks(&self, item_id: Uuid, ticks: i64) -> Result<bool, ServiceError> {
        let _ = (item_id, ticks);
        Ok(false)
    }

    /// The cumulative runtime of each of `folder_ids`, in one aggregate read:
    /// its stored `RunTimeTicks` and the sum of the `RunTimeTicks` of its
    /// non-folder descendants of `child_kinds` (a missing one counts 0) over
    /// the `AncestorIds` closure — upstream's `UpdateCumulativeRunTimeTicks`
    /// (`MetadataService.cs:485-503`) over the service's
    /// `GetChildrenForMetadataUpdates`. A folder with no such descendant sums
    /// to `Some(0)`; an id with no row is absent.
    ///
    /// The default knows of no folder (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn folder_run_time_sums(
        &self,
        folder_ids: &[Uuid],
        child_kinds: &[BaseItemKind],
    ) -> Result<HashMap<Uuid, FolderAggregate<i64>>, ServiceError> {
        let _ = (folder_ids, child_kinds);
        Ok(HashMap::new())
    }

    /// The date media was last added under each of `folder_ids`, in one
    /// aggregate read: its stored `DateLastMediaAdded` and the latest
    /// `DateCreated` of its non-folder, non-virtual descendants over the
    /// `AncestorIds` closure — upstream's `UpdateDateLastMediaAdded`
    /// (`MetadataService.cs:509-541`). `None` as the aggregate means no such
    /// descendant; an id with no row is absent.
    ///
    /// The default knows of no folder (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn folder_last_media_added(
        &self,
        folder_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, FolderAggregate<chrono::DateTime<chrono::Utc>>>, ServiceError> {
        let _ = folder_ids;
        Ok(HashMap::new())
    }

    /// The repository save an image mutation performs after it changed an item
    /// (`BaseItem.UpdateToRepositoryAsync(ItemUpdateType.ImageUpdate)`): stamps
    /// the row's `DateLastSaved` (so its Etag moves) and announces `ItemUpdated`
    /// to the library-changed notifier. Returns whether the row exists.
    ///
    /// A version merge or split, and the delete of a version, save each video
    /// whose version links they changed this way too.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn touch_item_updated(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        let _ = item_id;
        Ok(false)
    }

    /// Announces `ItemAdded` for a row created outside the library scan
    /// (which announces its own), as `LibraryManager.CreateItem` raises it for
    /// every new item. Returns whether the row exists.
    ///
    /// The default announces nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn report_item_added(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        let _ = item_id;
        Ok(false)
    }

    /// Writes an existing row's `DateLastMediaAdded`, when it differs, with
    /// its `DateLastSaved` stamp and nothing else — the targeted write of
    /// [`folder_last_media_added`](Self::folder_last_media_added)'s answer,
    /// as [`update_run_time_ticks`](Self::update_run_time_ticks) is of the
    /// runtime. `None` stores `NULL`: upstream's `DateTime.MinValue` for a
    /// folder with no media, which its mapper persists as `NULL`
    /// (`BaseItemMapper.cs:418`) and reads back as `MinValue` (`:234`).
    /// Returns whether the row was written.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn update_date_last_media_added(
        &self,
        item_id: Uuid,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool, ServiceError> {
        let _ = (item_id, at);
        Ok(false)
    }

    /// Writes an existing row's rating columns from `item` — `OfficialRating`,
    /// `UnratedType` and the parental score (`InheritedParentalRatingValue` /
    /// `…SubValue`) — with its `DateLastSaved` stamp and nothing else, then
    /// announces `ItemUpdated`. The save behind a box set's or playlist's
    /// re-rate from its members: a whole-row [`save_items`](Self::save_items)
    /// of a row read earlier would put back every other column as it was
    /// read, `Data` (the playlist shares) included. Returns whether the row
    /// was written.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn update_rating(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        let _ = item;
        Ok(false)
    }

    /// The ids of the rows of `kind` never refreshed (`DateLastRefreshed`
    /// unset), in id order — with `by_name_only`, only those in no library
    /// (no `TopParentId`: an artist known only by name). The persisted
    /// selection of the closing passes that refresh a by-name item once,
    /// when it is new (`ArtistsValidator.cs:86-91`, `StudiosValidator.cs:
    /// 69-84`): a refresh that fails leaves the row unstamped, so the next
    /// library validation selects it again.
    ///
    /// The default knows of no row (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn never_refreshed_ids(
        &self,
        kind: BaseItemKind,
        by_name_only: bool,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let _ = (kind, by_name_only);
        Ok(Vec::new())
    }

    /// The ids of the `MusicArtist` rows in no library (no `TopParentId`)
    /// that a folder-resolved artist of the same `CleanName` supersedes, in
    /// id order — the persisted selection of the by-name artist
    /// retirement.
    ///
    /// The default knows of no row (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn superseded_by_name_artists(&self) -> Result<Vec<Uuid>, ServiceError> {
        Ok(Vec::new())
    }

    /// The ids of the unlocked `MusicArtist` rows accessed by name (no
    /// `ParentId`) whose `CleanName` no artist or album-artist value an item
    /// still maps to carries, in id order: the by-name artists the library
    /// no longer credits (upstream `ArtistsValidator`'s dead artists).
    ///
    /// The default knows of no row (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn dead_by_name_artists(&self) -> Result<Vec<Uuid>, ServiceError> {
        Ok(Vec::new())
    }

    /// Stamps `DateLastRefreshed = at` on existing rows, with the
    /// `DateLastSaved = at` of the save that records it, and nothing else —
    /// the record of a completed refresh of an item whose refresh wrote
    /// nothing of its own (a by-name studio whose artwork the refresh looked
    /// for; upstream saves a first refresh). Returns how many rows were
    /// written.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn stamp_date_last_refreshed(
        &self,
        item_ids: &[Uuid],
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, ServiceError> {
        let _ = (item_ids, at);
        Ok(0)
    }

    /// Sets `item_id`'s `DateLastRefreshed` to `at`, and nothing else on the
    /// row. `None` clears it, so the next scan takes the item as never
    /// refreshed: the scan saves an item's row before what hangs off it, and
    /// the row carries no stamp until those writes are done, so a refresh
    /// cut short there is redone. Returns whether there is such a row.
    ///
    /// The default writes nothing and answers `false` (for stub/fake
    /// services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn set_date_last_refreshed(
        &self,
        item_id: Uuid,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool, ServiceError> {
        let _ = (item_id, at);
        Ok(false)
    }

    /// Records that `item_id`'s children-derived metadata is owed: a scan's
    /// walk is about to save the album for a change of its own, and the
    /// music pass after it derives the album's tags from its tracks. A scan
    /// stopped before that pass leaves the record, so the next one derives
    /// them. Recording an item twice keeps one record, and an item with no
    /// row is not recorded.
    ///
    /// The default records nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn record_pending_child_metadata(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let _ = item_id;
        Ok(())
    }

    /// The items [`record_pending_child_metadata`](Self::record_pending_child_metadata)
    /// recorded and no music pass has cleared since.
    ///
    /// The default knows of none (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn pending_child_metadata_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        Ok(Vec::new())
    }

    /// Clears `item_id`'s record: its children-derived metadata is derived.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn clear_pending_child_metadata(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let _ = item_id;
        Ok(())
    }

    /// Records that the `playlist.xml` or `collection.xml` of the playlist or
    /// box set `item_id` is older than the database, for a change that is
    /// stored in more than one transaction: call it before the first. A change
    /// stored in one records it there. An item with no row is not recorded.
    ///
    /// The default records nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn mark_container_file_stale(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let _ = item_id;
        Ok(())
    }

    /// The last change of the playlist or box set `item_id` that its file does
    /// not hold yet, as an id to clear it by. `None`: no such change is
    /// recorded, so the file may be read.
    ///
    /// The default knows of none (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn stale_container_file(&self, item_id: Uuid) -> Result<Option<String>, ServiceError> {
        let _ = item_id;
        Ok(None)
    }

    /// Every playlist and box set with a [`stale_container_file`](Self::stale_container_file).
    ///
    /// The default knows of none (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn stale_container_files(&self) -> Result<Vec<Uuid>, ServiceError> {
        Ok(Vec::new())
    }

    /// Clears `item_id`'s record, as long as `change` is still the last one:
    /// a change made while the file was being written keeps its own.
    ///
    /// The default writes nothing (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn clear_stale_container_file(
        &self,
        item_id: Uuid,
        change: &str,
    ) -> Result<(), ServiceError> {
        let _ = (item_id, change);
        Ok(())
    }

    /// `item_id`'s stored `PresentationUniqueKey`, read as that one column so
    /// a row the decoder rejects still answers. `None` for no row or no key.
    ///
    /// The default answers `None` (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn presentation_unique_key(&self, item_id: Uuid) -> Result<Option<String>, ServiceError> {
        let _ = item_id;
        Ok(None)
    }

    /// `item_id`'s stored `InheritedParentalRatingValue` and
    /// `InheritedParentalRatingSubValue`, read as those two columns so a row
    /// the decoder rejects still answers. `None` for no row or no score.
    ///
    /// The default answers `None` (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn stored_rating_score(
        &self,
        item_id: Uuid,
    ) -> Result<Option<(i64, Option<i64>)>, ServiceError> {
        let _ = item_id;
        Ok(None)
    }

    /// The locked metadata fields (`BaseItemMetadataFields`, upstream's
    /// `BaseItem.LockedFields`) of each of `item_ids`, in field order. An
    /// item with none is absent from the map.
    ///
    /// The default knows of no locks (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn locked_fields_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<MetadataField>>, ServiceError> {
        let _ = item_ids;
        Ok(HashMap::new())
    }

    /// Replaces an item's whole locked-field set with `field_ids` — the
    /// `BaseItemMetadataFields` half of upstream's item save, which deletes
    /// the item's rows and inserts the current `LockedFields`
    /// (`ItemPersistenceService.SaveItems`). The ids are `MetadataField`
    /// values as stored; like upstream's enum, a value this server does not
    /// name is kept (the read skips it). Duplicates are written once.
    ///
    /// The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn replace_locked_fields(
        &self,
        item_id: Uuid,
        field_ids: &[i32],
    ) -> Result<(), ServiceError> {
        let _ = (item_id, field_ids);
        Ok(())
    }

    /// Adds `field_ids` to an item's locked-field set without removing any it
    /// already has — upstream's `LockedFields.Concat(…).Distinct()` union for
    /// an NFO's `<lockedfields>`, which keeps stored ids this server does not
    /// name (a plain replace would drop them).
    ///
    /// The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn add_locked_fields(
        &self,
        item_id: Uuid,
        field_ids: &[i32],
    ) -> Result<(), ServiceError> {
        let _ = (item_id, field_ids);
        Ok(())
    }

    /// Sets a single image (`image`) on an item, replacing any existing rows of
    /// the same [`ImageType`] — the write path
    /// for an uploaded poster/backdrop/logo (`ImageController.SetItemImage`).
    ///
    /// The default is a no-op; the real service deletes the item's rows of that
    /// type and inserts the given one.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn set_item_image(
        &self,
        item_id: Uuid,
        image: &ItemImageInfo,
    ) -> Result<(), ServiceError> {
        let _ = (item_id, image);
        Ok(())
    }

    /// Replaces a multiple-image slot or appends beyond the current last slot.
    /// Single-image types retain the ordinary replacement operation.
    ///
    /// # Errors
    /// Returns a storage failure. Hosts supporting indexed artwork override this
    /// compatibility adapter; single-image stores use `set_item_image`.
    async fn set_item_image_at_index(
        &self,
        item_id: Uuid,
        image: &ItemImageInfo,
        _index: usize,
    ) -> Result<(), ServiceError> {
        self.set_item_image(item_id, image).await
    }

    /// Removes `item_id`'s `image_type` image whose path is `path` (as
    /// [`ItemRepository::get_image_infos`] reads it, expanded), the first in
    /// insertion order: `RemoveImage` in `BaseItem.DeleteImageAsync`, which
    /// removes the image its caller read and deleted the file of, wherever it
    /// sits by then. A path no row names removes nothing.
    ///
    /// The default removes nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn delete_item_image(
        &self,
        item_id: Uuid,
        image_type: ferrofin_model::entities::ImageType,
        path: &str,
    ) -> Result<(), ServiceError> {
        let _ = (item_id, image_type, path);
        Ok(())
    }

    /// The external ids already recorded for each of `item_ids`, keyed by item.
    ///
    /// A scanner reads these in batches ahead of its walk (one stored-row
    /// window of its plan at a time) so a re-scan resolves each item by
    /// the id a previous pass matched — C# `info.GetProviderId` — instead of
    /// searching by title again. The default is an empty map, for stub
    /// services with no store behind them.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn provider_ids_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
        let _ = item_ids;
        Ok(std::collections::HashMap::new())
    }

    /// Upserts one `(ProviderId, ProviderValue)` external-id row for an item
    /// (`BaseItemProviders`) — the write path behind provider-id lookups such
    /// as [`ItemRepository::get_items_with_provider_id`].
    ///
    /// The default is a no-op (for stub/fake services); the real service
    /// replaces the item's existing row of the same provider key.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn save_provider_id(
        &self,
        item_id: Uuid,
        provider: &str,
        value: &str,
    ) -> Result<(), ServiceError> {
        let _ = (item_id, provider, value);
        Ok(())
    }

    /// Replaces an item's whole external-id set (`BaseItemProviders`) with
    /// `ids` — the C# `item.ProviderIds = searchResult.ProviderIds` assignment
    /// behind "Identify → Apply": rows the new set lacks are removed, the rest
    /// upserted, atomically.
    ///
    /// The default is a no-op (for stub/fake services).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn replace_provider_ids(
        &self,
        item_id: Uuid,
        ids: &[(String, String)],
    ) -> Result<(), ServiceError> {
        let _ = (item_id, ids);
        Ok(())
    }

    /// [`Self::replace_provider_ids`] for many items in one write: each item's
    /// external-id set becomes the one given with it.
    ///
    /// The default replaces them one item at a time.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn replace_provider_ids_for_items(
        &self,
        items: &[(Uuid, Vec<(String, String)>)],
    ) -> Result<(), ServiceError> {
        for (item_id, ids) in items {
            self.replace_provider_ids(*item_id, ids).await?;
        }
        Ok(())
    }

    /// Restores retained history using the item's persisted user-data keys.
    /// Existing destination state wins for each user and leaves that user's
    /// snapshot available for other destinations. Restored rows have no
    /// retention timestamp. Safe to repeat after an id or metadata change.
    async fn reattach_user_data(&self, item: &BaseItemEntity) -> Result<(), ServiceError>;

    /// Recovers detached history against persisted identities after pruning.
    /// Includes destinations outside the current scan scope, for watcher events
    /// delivered in separate scans. The default is a no-op for fake stores.
    async fn reattach_all_user_data(&self) -> Result<(), ServiceError> {
        Ok(())
    }

    /// A counter that moves whenever history is detached for recovery (an item
    /// with user data deleted): two equal readings mean nothing was detached
    /// between them, so compare readings for equality only (a database
    /// restored from an older backup reads lower). It counts per database,
    /// whichever service instance did the detaching, and survives a restart.
    ///
    /// `None` means the store cannot tell, so a caller must assume history was
    /// detached; the default, for stub/fake services.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn user_data_detach_epoch(&self) -> Result<Option<i64>, ServiceError> {
        Ok(None)
    }

    /// Port of `UpdateInheritedValues`, which a library validation runs once
    /// its post-scan tasks are done (`RunPostScanTasks`): deletes every
    /// `ItemValuesMap` row whose value is of type `InheritedTags` (6), keeping
    /// the `ItemValues` rows. Ferrofin writes none, and nothing reads them
    /// (the tag filters read `Tags`); an adopted database may still hold the
    /// ones Jellyfin saved since its last scan.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn update_inherited_values(&self) -> Result<(), ServiceError>;
}

fn _assert_object_safe_item_persistence_service(_: &dyn ItemPersistenceService) {}

/// One by-name row for [`ItemCountService::get_item_counts_for_name_items`],
/// carrying the name columns the count queries key on.
///
/// Both names are `Option` so a `NULL` column stays distinguishable from an
/// empty string, exactly as the row reads out of `BaseItems`.
#[derive(Debug, Clone, Copy)]
pub struct NameItemRow<'a> {
    /// The by-name item's id.
    pub id: Uuid,
    /// The row's `Name` — the key a `Person`'s credits are counted by
    /// (upstream matches `m.People.Name == item.Name`).
    pub name: Option<&'a str>,
    /// The row's `CleanName` — the key every other by-name kind counts by,
    /// through `ItemValues`.
    pub clean_name: Option<&'a str>,
}

/// Counts items and played descendants.
///
/// Port of `IItemCountService`. The C# value tuples become [`PlayedAndTotal`];
/// the `User` argument becomes a [`UserEntity`] reference.
#[async_trait]
pub trait ItemCountService: Send + Sync {
    /// Counts owned extras for a page in batches, without loading media rows.
    ///
    /// Keys are owner ids; absent keys mean zero. Counts use `ExtraType`, not
    /// browse ancestry, and exclude theme media and untyped owned items.
    async fn get_extra_counts_batch(
        &self,
        owner_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, ExtraCounts>, ServiceError>;

    /// Counts the items matching the filter.
    async fn get_count(&self, filter: &InternalItemsQuery) -> Result<i32, ServiceError>;

    /// Gets item counts grouped by kind for the filter.
    async fn get_item_counts(
        &self,
        filter: &InternalItemsQuery,
    ) -> Result<ItemCounts, ServiceError>;

    /// Gets item counts for a by-name item via the optimized path.
    async fn get_item_counts_for_name_item(
        &self,
        kind: BaseItemKind,
        id: Uuid,
        related_item_kinds: &[BaseItemKind],
        access_filter: &InternalItemsQuery,
    ) -> Result<ItemCounts, ServiceError>;

    /// Batch form of [`Self::get_item_counts_for_name_item`] for a page of
    /// by-name items of the same `kind`: one entry per row (a row without the
    /// name column its kind counts by reports zeros). The default loops the
    /// per-item form; the concrete service overrides it with a grouped query.
    ///
    /// Takes whole [`NameItemRow`]s rather than ids because the caller is
    /// projecting those very rows: passing the name columns along saves the
    /// service a `SELECT "Id","Name"` / `SELECT "Id","CleanName"` round trip
    /// that re-reads what the caller already holds.
    async fn get_item_counts_for_name_items(
        &self,
        kind: BaseItemKind,
        rows: &[NameItemRow<'_>],
        related_item_kinds: &[BaseItemKind],
        access_filter: &InternalItemsQuery,
    ) -> Result<HashMap<Uuid, ItemCounts>, ServiceError> {
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            out.insert(
                row.id,
                self.get_item_counts_for_name_item(kind, row.id, related_item_kinds, access_filter)
                    .await?,
            );
        }
        Ok(out)
    }

    /// Gets both played and total descendant counts of `ancestor_id`.
    async fn get_played_and_total_count(
        &self,
        filter: &InternalItemsQuery,
        ancestor_id: Uuid,
    ) -> Result<PlayedAndTotal, ServiceError>;

    /// Gets played/total counts of the countable leaves below the links of
    /// `parent_id` (a box set or playlist), following linked folders down
    /// (`GetPlayedAndTotalCountFromLinkedChildren`).
    async fn get_played_and_total_count_from_linked_children(
        &self,
        filter: &InternalItemsQuery,
        parent_id: Uuid,
    ) -> Result<PlayedAndTotal, ServiceError>;

    /// Batch-fetches played/total counts for several folders. A folder whose
    /// counts are 0/0 has no entry (`GetPlayedAndTotalCountBatch`): the DTO
    /// fill counts it per item (`Folder.FillUserDataDtoValues`), while the
    /// `IsPlayed` filter reads a missing entry as 0/0 (`UserViewBuilder.Filter`).
    async fn get_played_and_total_count_batch(
        &self,
        folder_ids: &[Uuid],
        user: &UserEntity,
    ) -> Result<HashMap<Uuid, PlayedAndTotal>, ServiceError>;

    /// Batch-fetches child counts for several parent folders.
    async fn get_child_count_batch(
        &self,
        parent_ids: &[Uuid],
        user_id: Option<Uuid>,
    ) -> Result<HashMap<Uuid, i32>, ServiceError>;

    /// [`Self::get_child_count_batch`] for a user the caller has already read:
    /// the same counts, without reading the user's row again.
    async fn get_child_count_batch_for(
        &self,
        parent_ids: &[Uuid],
        user: Option<&UserEntity>,
    ) -> Result<HashMap<Uuid, i32>, ServiceError> {
        let user_id = user.and_then(|user| Uuid::parse_str(&user.id).ok());
        self.get_child_count_batch(parent_ids, user_id).await
    }

    /// How many LINKED children each of `parent_ids` has — C#
    /// `Folder.LinkedChildren.Length`, the playlist-entry / merged-version edge
    /// list, not the hierarchical `ParentId` children.
    ///
    /// Distinct from [`Self::get_child_count_batch`], which prefers linked
    /// children but falls back to hierarchical ones and is only ever consulted
    /// when the caller asked for the `ChildCount` field.
    /// `DtoService.AttachUserSpecificInfo` needs the raw linked count for the
    /// `MusicAlbum`/`Season`/`Playlist` shortcut, which runs with no field gate
    /// at all (v10.11.8 Emby.Server.Implementations/Dto/DtoService.cs:472-486).
    /// A parent with no linked children is absent from the map.
    async fn get_linked_children_count_batch(
        &self,
        parent_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, i32>, ServiceError>;
}

fn _assert_object_safe_item_count_service(_: &dyn ItemCountService) {}

/// Reads and writes an item's chapter rows.
///
/// Port of `IChapterRepository`. C# `ChapterInfo` becomes [`ChapterEntity`].
#[async_trait]
pub trait ChapterRepository: Send + Sync {
    /// Deletes all chapters of an item.
    async fn delete_chapters(&self, item_id: Uuid) -> Result<(), ServiceError>;

    /// Replaces an item's chapters with the given set.
    async fn save_chapters(
        &self,
        item_id: Uuid,
        chapters: &[ChapterEntity],
    ) -> Result<(), ServiceError>;

    /// Gets all chapters of an item, in order.
    async fn get_chapters(&self, item_id: Uuid) -> Result<Vec<ChapterEntity>, ServiceError>;

    /// Gets every chapter for a set of item ids in one query, keyed by item. The
    /// default loops [`Self::get_chapters`]; the concrete repository overrides it
    /// with a single `ItemId IN (…)` query for list DTO projection.
    async fn get_chapters_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<ChapterEntity>>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &id in item_ids {
            map.insert(id, self.get_chapters(id).await?);
        }
        Ok(map)
    }

    /// Gets a single chapter of an item by index, or `None`.
    async fn get_chapter(
        &self,
        item_id: Uuid,
        index: i32,
    ) -> Result<Option<ChapterEntity>, ServiceError>;
}

fn _assert_object_safe_chapter_repository(_: &dyn ChapterRepository) {}

/// Reads and writes an item's media-stream rows.
///
/// Port of `IMediaStreamRepository`. C# `MediaStream` becomes
/// [`MediaStreamInfoEntity`] at this persistence layer.
#[async_trait]
pub trait MediaStreamRepository: Send + Sync {
    /// Gets the media streams matching a filter.
    async fn get_media_streams(
        &self,
        filter: &MediaStreamQuery,
    ) -> Result<Vec<MediaStreamInfoEntity>, ServiceError>;

    /// Gets every media stream for a set of item ids in one query, keyed by item.
    ///
    /// The batch form used to project a whole page of DTOs without an N+1 — the
    /// 2-connection SQLite pool makes query count the dominant cost. The default
    /// loops [`Self::get_media_streams`] so alternate impls compile unchanged; the
    /// concrete repository overrides it with a single `ItemId IN (…)` query.
    async fn get_media_streams_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<MediaStreamInfoEntity>>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &id in item_ids {
            map.insert(
                id,
                self.get_media_streams(&MediaStreamQuery {
                    item_id: id,
                    ..MediaStreamQuery::default()
                })
                .await?,
            );
        }
        Ok(map)
    }

    /// Stores in item `item_id`'s `Data` the `HasSubtitles` its stream rows
    /// hold now: whether one is a subtitle, as `FFProbeVideoInfo.cs:270` sets
    /// it over the streams the probe saves. Only `Data` keeps it, which a
    /// returned Jellyfin reads. The rows are read and the flag written in one
    /// statement, so it agrees with the rows whatever wrote them before. A
    /// `NULL` or empty `Data` becomes an object holding the flag, and a blob
    /// without the key gains it. Writes nothing when the flag already agrees,
    /// when `Data` is not a JSON object, or when there is no such row.
    ///
    /// The default (a stub/fake repository) writes nothing.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn sync_has_subtitles(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let _ = item_id;
        Ok(())
    }

    /// The subset of `item_ids` with at least one subtitle stream row.
    ///
    /// Backs the DTO builder's per-page `HasSubtitles` (C# stores the flag on
    /// the video entity; here it derives from `MediaStreamInfos`, which both
    /// Jellyfin and Ferrofin scans populate). The default filters the full
    /// stream batch; the concrete repository overrides it with an ids-only
    /// query so list pages don't materialize stream rows.
    async fn get_item_ids_with_subtitles(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, ServiceError> {
        let map = self.get_media_streams_batch(item_ids).await?;
        // Stored `StreamType` discriminant 2 = Subtitle.
        Ok(map
            .into_iter()
            .filter(|(_, rows)| rows.iter().any(|r| r.stream_type == 2))
            .map(|(id, _)| id)
            .collect())
    }

    /// The subset of `item_ids` with at least one LYRIC stream row.
    ///
    /// Backs the DTO builder's `HasLyrics`, which C# emits on every `Audio` DTO
    /// outside the `ItemFields` system (`if (item is Audio audio)
    /// dto.HasLyrics = audio.GetMediaStreams().Any(s => s.Type ==
    /// MediaStreamType.Lyric);`, v10.11.8
    /// Emby.Server.Implementations/Dto/DtoService.cs:308-311; the same line is
    /// DtoService.cs:421 on upstream master). The default
    /// filters the full stream batch; the concrete repository overrides it with
    /// an ids-only query so a music page does not materialize stream rows —
    /// same shape, and same reason for the override, as
    /// [`Self::get_item_ids_with_subtitles`].
    async fn get_item_ids_with_lyrics(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        let map = self.get_media_streams_batch(item_ids).await?;
        // Stored `StreamType` discriminant 5 = Lyric
        // (`ferrofin_core::db_error::media_stream_type_disc`).
        Ok(map
            .into_iter()
            .filter(|(_, rows)| rows.iter().any(|r| r.stream_type == 5))
            .map(|(id, _)| id)
            .collect())
    }

    /// Gets the distinct language codes for a stream type across the library.
    async fn get_media_stream_languages(
        &self,
        stream_type: MediaStreamType,
    ) -> Result<Vec<String>, ServiceError>;

    /// Replaces an item's media streams with the given set.
    async fn save_media_streams(
        &self,
        item_id: Uuid,
        streams: &[MediaStreamInfoEntity],
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe_media_stream_repository(_: &dyn MediaStreamRepository) {}

/// Reads and writes an item's media-attachment rows.
///
/// Port of `IMediaAttachmentRepository`. C# `MediaAttachment` becomes
/// [`AttachmentStreamInfoEntity`].
#[async_trait]
pub trait MediaAttachmentRepository: Send + Sync {
    /// Gets the media attachments matching a filter.
    async fn get_media_attachments(
        &self,
        filter: &MediaAttachmentQuery,
    ) -> Result<Vec<AttachmentStreamInfoEntity>, ServiceError>;

    /// Batch form of [`Self::get_media_attachments`] for a page of items, keyed
    /// by item; items with no attachments are absent. The default loops the
    /// single-item form; the concrete repository runs one `IN (…)` query.
    async fn get_media_attachments_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<AttachmentStreamInfoEntity>>, ServiceError>
    {
        let mut map = std::collections::HashMap::new();
        for &item_id in item_ids {
            let rows = self
                .get_media_attachments(&MediaAttachmentQuery {
                    item_id,
                    index: None,
                })
                .await?;
            if !rows.is_empty() {
                map.insert(item_id, rows);
            }
        }
        Ok(map)
    }

    /// Replaces an item's media attachments with the given set.
    async fn save_media_attachments(
        &self,
        item_id: Uuid,
        attachments: &[AttachmentStreamInfoEntity],
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe_media_attachment_repository(_: &dyn MediaAttachmentRepository) {}

/// One item's stored rows besides its `BaseItems` row, as
/// [`ItemPersistenceService::scan_stored_links`] reads them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoredItemLinks {
    /// The item's `BaseItemImageInfos` rows, in type-then-row order, their
    /// paths expanded as every image read expands them.
    pub images: Vec<ItemImageInfo>,
    /// The item's `AncestorIds` closure.
    pub ancestors: Vec<Uuid>,
    /// The paths of its external subtitle streams (`IsExternal`), upstream's
    /// `Video.SubtitleFiles`.
    pub external_subtitles: Vec<String>,
    /// The paths of its external audio streams, upstream's `Video.AudioFiles`.
    pub external_audio: Vec<String>,
    /// Its embedded pictures (`EmbeddedImage` stream rows, with their index
    /// and comment): what `AudioImageProvider` reads (`GetMediaStreams`) when
    /// the scan does not probe the file again.
    pub embedded_images: Vec<MediaStreamInfoEntity>,
    /// Its locked metadata fields (`BaseItemMetadataFields`), which the scan's
    /// merge never overwrites.
    pub locked_fields: Vec<MetadataField>,
}

/// One stored item as a path-scoped scan reads it: enough to find the item
/// a changed path belongs to ([`ItemPersistenceService::items_at_paths`])
/// and to tell whether a row under a scanned path is gone
/// ([`ItemPersistenceService::items_in_scope`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemPathRow {
    /// The item's id.
    pub id: Uuid,
    /// Its stored `Type` (the full type name).
    pub item_type: String,
    /// Its `Path`, `None` for a path-less item (a virtual season).
    pub path: Option<String>,
    /// Its `ParentId`: where a path-less item sits.
    pub parent_id: Option<Uuid>,
    /// Its `ExtraType`, set for an extra (a trailer, a theme song, …) and
    /// for nothing else — an owned part or alternate version has none.
    pub extra_type: Option<i32>,
}

/// An owner whose extras a refresh reached
/// ([`ItemPersistenceService::copy_owner_metadata_to_extras`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerExtrasRefresh {
    /// The owner: a primary item, or one of its local alternate versions (an
    /// extra is owned by the version it is named after).
    pub owner: Uuid,
    /// The extras of `owner` the refresh found, when it looked for all of
    /// them (`FindExtras`, run by a library scan and by the owner's own
    /// refresh); `None` when it did not.
    pub found: Option<Vec<Uuid>>,
    /// Whether the refresh created, re-owned or renamed one of them, or
    /// ran in full (`FullRefresh` or "Replace all metadata").
    pub changed: bool,
    /// The extras of `owner` the refresh already saved from its title
    /// metadata, copied onto each before its own readers merged on
    /// (`RefreshMetadataForOwnedItem` copies, then refreshes the extra), so
    /// the copy leaves them as they are.
    pub titled: Vec<Uuid>,
}

/// One stored season with no folder of its own
/// ([`ItemPersistenceService::pathless_seasons`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathlessSeasonRow {
    /// The season's id.
    pub id: Uuid,
    /// Its `ParentId`: the series it belongs to.
    pub series_id: Uuid,
    /// Its `IndexNumber`, the season number (`None`: "Season Unknown").
    pub index_number: Option<i64>,
    /// Its `Name`, which its episodes carry as their `SeasonName`.
    pub name: Option<String>,
}

/// One library's media locations and the scanner generation whose full scan
/// last went over it ([`ItemPersistenceService::library_locations`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryLocations {
    /// The library's `CollectionFolder` id.
    pub id: Uuid,
    /// Its media folders, as stored (`%AppDataPath%`-style tokens unexpanded).
    pub locations: Vec<String>,
    /// The scanner generation of the last full scan that ran to its end and
    /// skipped none of its stored rows; `None` when this build's scanner (or
    /// any Ferrofin since the marker exists) never did.
    pub scanned_by: Option<String>,
}

/// A deleted primary video's version promoted in its place
/// ([`ItemPersistenceService::promote_version`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionPromotion {
    /// The primary being deleted.
    pub old_primary: Uuid,
    /// The version that takes its place.
    pub new_primary: Uuid,
    /// The new primary's `LocalAlternateVersions`: the old primary's less
    /// the new primary's own path.
    pub local_versions: Vec<String>,
    /// The other remaining versions, each with whether it is a local
    /// version (owned by the new primary) or a linked one (owned by nothing).
    pub others: Vec<(Uuid, bool)>,
}

/// One primary video's local alternate versions, as a scan resolved them
/// ([`ItemPersistenceService::sync_local_versions`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalVersionGroup {
    /// The primary video.
    pub primary: Uuid,
    /// Its local versions, in the resolver's order — `None` when the scan
    /// does not know the group (it was cancelled before the primary, or did
    /// not plan it): then only `released` is acted on, and every other row
    /// stays as it is.
    pub versions: Option<Vec<Uuid>>,
    /// The versions the scan took out of the group: owned by the primary
    /// before the scan's save, and no longer.
    pub released: Vec<Uuid>,
}

/// One playlist a library scan resolved off disk
/// ([`ItemPersistenceService::sync_scanned_playlists`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScannedPlaylist {
    /// The playlist.
    pub id: Uuid,
    /// The members its local reader returned, in order — `None` when no
    /// reader ran or none had anything to say (`HasMetadata` false), which
    /// leaves the stored members alone. Entries that resolve to no stored
    /// item are kept apart
    /// ([`ItemPersistenceService::missing_playlist_entries`]).
    pub members: Option<Vec<PlaylistMember>>,
    /// Whether `members` are a playlist file's entries
    /// (`PlaylistItemsProvider`), which count only when one of them names a
    /// stored item; a `playlist.xml`'s count whatever they name.
    pub from_file: bool,
    /// Whether `members` and `shares` replace the stored ones, or come first
    /// with the stored ones not among them appended (`PlaylistMetadataService.
    /// MergeData` with `replaceData` false).
    pub replace: bool,
    /// The shares its `playlist.xml` names, in file order — `None` when no
    /// `playlist.xml` was read, which leaves the stored shares alone. Merged
    /// as `PlaylistMetadataService.MergeData` merges them: they replace the
    /// stored ones when `replace` is set or none is stored (an empty list
    /// removes every share), else they come first and the stored shares of
    /// the other users follow.
    pub shares: Option<Vec<ferrofin_model::entities_media::PlaylistUserPermissions>>,
}

/// A playlist's owner and shares as its permission rows hold them
/// ([`ItemPersistenceService::playlist_ownership`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistOwnership {
    /// The owner; `None` when the row names none.
    pub owner: Option<Uuid>,
    /// Every share row, in share order.
    pub shares: Vec<ferrofin_model::entities_media::PlaylistUserPermissions>,
}

/// One entry a playlist's local reader returned — the C# `LinkedChild`: an
/// item id, a path, or both (the path wins when it names a stored item).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistMember {
    /// The item's id (`playlist.xml`'s `<ItemId>`), the fallback when its
    /// path names no stored item.
    pub item_id: Option<Uuid>,
    /// The item's path, resolved as `LibraryManager.FindByPath` does.
    pub path: Option<String>,
    /// A playlist file's entry that is no file in a library's folders
    /// (`PlaylistItemsProvider.TryResolvePlaylistItem`): it names no item
    /// whatever is stored at its path.
    pub not_found: bool,
}

/// One stored item to move to a new identity
/// ([`ItemPersistenceService::rekey_items`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRekey {
    /// The stored id.
    pub from: Uuid,
    /// The id the item's new kind derives.
    pub to: Uuid,
    /// The new kind's stored type name.
    pub type_name: String,
    /// The folders named after the item that were moved from the old id's
    /// name to the new one's, `(old, new)`: stored paths under the old folder
    /// (images, external streams, chapter images) follow.
    pub dirs: Vec<(String, String)>,
    /// Other stored rows standing for the same item (at its path), folded
    /// into it once moved: their user data, links and references follow,
    /// and they are deleted. It may hold `to` itself, stored: that row folds
    /// into `from` first, and `from` then moves to its id.
    pub merged: Vec<Uuid>,
    /// Whether the item is an extra (planned so): a merged row's version
    /// link is never carried to it — the containers' version entries for
    /// that row go instead.
    pub extra: bool,
}

/// [`ItemUserWeight::keep_rank`]: the highest is kept.
pub type ItemKeepRank = (
    bool,
    Option<chrono::DateTime<chrono::Utc>>,
    i64,
    bool,
    bool,
    std::cmp::Reverse<Uuid>,
);

/// What users made of one stored item
/// ([`ItemPersistenceService::item_user_weights`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemUserWeight {
    /// The item's id.
    pub id: Uuid,
    /// Whether any user data names it.
    pub has_user_data: bool,
    /// The latest `LastPlayedDate` of its user data.
    pub last_played: Option<chrono::DateTime<chrono::Utc>>,
    /// The highest `PlayCount` of its user data.
    pub play_count: i64,
    /// Whether a user edited it: `IsLocked`, or a locked field
    /// (`BaseItemMetadataFields`).
    pub edited: bool,
    /// Whether a playlist or collection links it (`LinkedChildren`).
    pub linked: bool,
}

impl ItemUserWeight {
    /// The rank of the row to keep when several stand for one item, the
    /// highest kept: a row with user data first, by the latest
    /// `LastPlayedDate` then the highest `PlayCount` — upstream's order for
    /// duplicate user data (`ItemPersistenceService.cs:103-110`) — then a
    /// row a user edited, then a row a playlist or collection links, then
    /// the lower id.
    #[must_use]
    pub fn keep_rank(&self) -> ItemKeepRank {
        (
            self.has_user_data,
            self.last_played,
            self.play_count,
            self.edited,
            self.linked,
            std::cmp::Reverse(self.id),
        )
    }

    /// Whether users made nothing of the row: no user data, no edit.
    #[must_use]
    pub fn is_bare(&self) -> bool {
        !self.has_user_data && !self.edited
    }

    /// No user data and no links: a stored row whose weights were not read.
    #[must_use]
    pub fn none(id: Uuid) -> Self {
        Self {
            id,
            has_user_data: false,
            last_played: None,
            play_count: 0,
            edited: false,
            linked: false,
        }
    }
}

/// One stored row under another, as
/// [`ItemPersistenceService::child_links`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemChildLink {
    /// The row's id.
    pub id: Uuid,
    /// Its `ParentId`.
    pub parent_id: Option<Uuid>,
    /// Its `SeasonId`: an episode of a virtual season is stored under its
    /// series and names the season only here.
    pub season_id: Option<Uuid>,
    /// Its `OwnerId` (an extra's owner, or the primary of a stacked part or
    /// a local alternate version).
    pub owner_id: Option<Uuid>,
    /// Its `ExtraType`: set for an extra, `None` for a part or a version.
    pub extra_type: Option<i32>,
    /// Its `Path`.
    pub path: Option<String>,
}

/// What a previous scan already recorded about one image file: the probed
/// dimensions, the blurhash, and the file mtime those were computed from.
///
/// Returned by
/// [`ItemPersistenceService::image_metadata_for_items`] and consumed by the
/// scan's port of C#'s `LibraryManager.ImageNeedsRefresh`, and by its credited
/// people's image write, which looks only for a stored `Primary`.
#[derive(Debug, Clone)]
pub struct StoredImageMetadata {
    /// The item the row belongs to.
    pub item_id: Uuid,
    /// The row's image type.
    pub image_type: ImageType,
    /// The image file's path — the identity of the artwork on disk —
    /// expanded as every image read expands it.
    pub path: String,
    /// The stored pixel width (`0` when never probed).
    pub width: i32,
    /// The stored pixel height (`0` when never probed).
    pub height: i32,
    /// The stored blurhash, absent when never computed.
    pub blur_hash: Option<String>,
    /// The file mtime the stored values were computed from.
    pub date_modified: chrono::DateTime<chrono::Utc>,
}

/// The outcome of writing one credited person via
/// [`PeopleRepository::update_people`] — enough for the caller to fetch that
/// person's remote artwork and biography.
#[derive(Debug, Clone)]
pub struct WrittenPerson {
    /// The materialized `Person` item id.
    pub id: Uuid,
    /// Whether the person's item still lacks a biography. The caller fetches
    /// details only for these, and only while the person was never refreshed.
    pub needs_details: bool,
    /// The credit's remote profile-image URL, when present: the caller gives
    /// it to a person that has no `Primary` yet.
    pub image_url: Option<String>,
    /// Whether a plugin named `image_url`: its download follows no redirect.
    pub image_from_plugin: bool,
    /// The remote provider id (TMDB person id) for a biography lookup.
    pub provider_id: Option<i64>,
}

/// A `Person` item's biographical fields.
#[derive(Debug, Clone, Default)]
pub struct PersonMetadata {
    /// The biography text.
    pub overview: Option<String>,
    /// The birthday.
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    /// The date of death.
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    /// The place of birth.
    pub birthplace: Option<String>,
}

/// Reads and writes an item's people rows.
///
/// Port of `IPeopleRepository`. C# `PersonInfo` becomes [`PeopleEntity`].
#[async_trait]
pub trait PeopleRepository: Send + Sync {
    /// Gets the people matching a filter, paginated.
    async fn get_people(
        &self,
        filter: &InternalPeopleQuery,
    ) -> Result<QueryResult<PeopleEntity>, ServiceError>;

    /// Gets the full credited cast/crew for a set of item ids in one query, keyed
    /// by item and in each item's credit order — the batch form used to project a
    /// page of DTOs without a `get_people` per item. The default loops the
    /// single-item form; the concrete repository overrides it.
    async fn get_people_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<PeopleEntity>>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &id in item_ids {
            let people = self
                .get_people(&InternalPeopleQuery {
                    item_id: id,
                    ..InternalPeopleQuery::default()
                })
                .await?
                .items;
            map.insert(id, people);
        }
        Ok(map)
    }

    /// Derives each name's configured by-name Person item id, in input order.
    ///
    /// This is the read-only identity half of Jellyfin's GetPerson: it uses
    /// Person.GetPath and the configured item-id mode, never a credit-row id
    /// or a generic matching-name row. Callers must verify the derived item
    /// exists and is a Person. An unwired identity yields missing slots. The
    /// person reads use [`Self::find_person_item_ids`], which reads the rows.
    async fn get_person_item_ids(
        &self,
        names: &[String],
    ) -> Result<Vec<Option<Uuid>>, ServiceError> {
        Ok(vec![None; names.len()])
    }

    /// The stored `Person` item each name (trimmed) reads, in input order:
    /// Jellyfin's `LibraryManager.GetPerson`, the item at the id the name
    /// derives when it is a `Person`, so spellings sharing a clean name are
    /// each their own person. It reads the rows, where
    /// [`Self::get_person_item_ids`] (the NFO saver's) only derives the current
    /// id: an item the write path keeps under the older derivation is the
    /// name's too. With no item at either id, the name reads an item whose own
    /// name derives the same id and shares its clean name (the same person,
    /// in a database whose stored ids are not the derived ones). `None` where
    /// there is none, or the name is blank.
    async fn find_person_item_ids(
        &self,
        names: &[String],
    ) -> Result<Vec<Option<Uuid>>, ServiceError> {
        Ok(vec![None; names.len()])
    }

    /// Replaces an item's people with the given set, materializing a browsable
    /// `Person` item per credit, which takes the external ids its credit names
    /// (`SavePeopleMetadataAsync`).
    ///
    /// Returns a [`WrittenPerson`] per credited person so the caller (which has
    /// the HTTP/filesystem access the repository lacks) can download artwork and
    /// fetch biographies for the people still lacking them.
    async fn update_people(
        &self,
        item_id: Uuid,
        people: &[PeopleEntity],
    ) -> Result<Vec<WrittenPerson>, ServiceError>;

    /// Sets a `Person` item's biographical fields (C# person-provider write).
    async fn set_person_metadata(
        &self,
        person_id: Uuid,
        metadata: PersonMetadata,
    ) -> Result<(), ServiceError>;

    /// Gets the distinct people names matching a filter.
    async fn get_people_names(
        &self,
        filter: &InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError>;
}

fn _assert_object_safe_people_repository(_: &dyn PeopleRepository) {}

/// Reads and writes an item's keyframe rows.
///
/// Port of `IKeyframeRepository`. C# `KeyframeData` becomes
/// [`KeyframeDataEntity`].
#[async_trait]
pub trait KeyframeRepository: Send + Sync {
    /// Gets the keyframe data rows for an item.
    async fn get_keyframe_data(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<KeyframeDataEntity>, ServiceError>;

    /// Persists keyframe data for an item.
    async fn save_keyframe_data(
        &self,
        item_id: Uuid,
        data: &KeyframeDataEntity,
    ) -> Result<(), ServiceError>;

    /// Deletes an item's keyframe data.
    async fn delete_keyframe_data(&self, item_id: Uuid) -> Result<(), ServiceError>;

    /// Starts watching the item's keyframe data for
    /// [`Self::delete_keyframe_data`], before an extraction runs, for
    /// [`Self::save_extracted_keyframe_data`]. The default watches nothing; an
    /// implementation whose deletion can land during an extraction overrides
    /// both.
    async fn watch_keyframe_data(&self, item_id: Uuid) -> Watch<Uuid> {
        Watch::detached(item_id)
    }

    /// Saves an extraction's keyframes unless the item's keyframe data was
    /// deleted since `watch` began: a changed file's prune, which the old
    /// file's keyframes would undo. Whether they were saved. The default always
    /// saves.
    async fn save_extracted_keyframe_data(
        &self,
        watch: Watch<Uuid>,
        data: &KeyframeDataEntity,
    ) -> Result<bool, ServiceError> {
        self.save_keyframe_data(*watch.key(), data).await?;
        Ok(true)
    }
}

fn _assert_object_safe_keyframe_repository(_: &dyn KeyframeRepository) {}

/// Queries and mutates linked-children relationships.
///
/// Port of `ILinkedChildrenService`. The `FindArtists` result's `MusicArtist[]`
/// becomes `Vec<BaseItemEntity>` (artists are item rows), and the
/// `LinkedChildType`/parent-type filters become plain `i32`/[`BaseItemKind`].
#[async_trait]
pub trait LinkedChildrenService: Send + Sync {
    /// Gets the ids of a parent's linked children, optionally filtered by type.
    async fn get_linked_children_ids(
        &self,
        parent_id: Uuid,
        child_type: Option<i32>,
    ) -> Result<Vec<Uuid>, ServiceError>;

    /// Resolves artist names to their candidate matching item rows.
    async fn find_artists(
        &self,
        artist_names: &[String],
    ) -> Result<HashMap<String, Vec<BaseItemEntity>>, ServiceError>;

    /// Gets parents that manually reference `child_id`, optionally by type.
    async fn get_manual_linked_parent_ids(
        &self,
        child_id: Uuid,
        parent_type: Option<BaseItemKind>,
    ) -> Result<Vec<Uuid>, ServiceError>;

    /// Re-routes linked-children references from one child to another, returning
    /// the parent ids that were modified.
    async fn reroute_linked_children(
        &self,
        from_child_id: Uuid,
        to_child_id: Uuid,
    ) -> Result<Vec<Uuid>, ServiceError>;

    /// Creates or updates a single linked-child entry.
    async fn upsert_linked_child(
        &self,
        parent_id: Uuid,
        child_id: Uuid,
        child_type: i32,
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe_linked_children_service(_: &dyn LinkedChildrenService) {}

/// Computes next-up episodes.
///
/// Port of `INextUpService`. The C# `DateTime dateCutoff` becomes a
/// [`chrono::DateTime<Utc>`](chrono::DateTime).
#[async_trait]
pub trait NextUpService: Send + Sync {
    /// Gets the series presentation keys eligible for next-up.
    async fn get_next_up_series_keys(
        &self,
        filter: &InternalItemsQuery,
        date_cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<String>, ServiceError>;

    /// Batch-computes next-up episodes for several series keys.
    async fn get_next_up_episodes_batch(
        &self,
        filter: &InternalItemsQuery,
        series_keys: &[String],
        include_specials: bool,
        include_watched_for_rewatching: bool,
    ) -> Result<HashMap<String, NextUpEpisodeBatchResult>, ServiceError>;

    /// Reads the full rows of the given episodes, keyed by id: the picks of
    /// the requested page, specials included, once the batch has decided and
    /// ordered them (a pick [`Self::get_preferred_versions`] swapped, as that
    /// version). An id with no row has no entry.
    async fn get_next_up_episode_rows(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError>;

    /// Port of `TVSeriesManager.GetPreferredVersion`, for the picks of the
    /// requested page whose last watched episode was played as an alternate
    /// version: each `(pick, last watched episode, its versions played last)`
    /// ([`NextUpEpisodeUserData::played_versions`]) is answered, in order, with
    /// the version of the pick whose media source has the played version's
    /// source name, or `None` to keep the pick.
    async fn get_preferred_versions(
        &self,
        picks: &[(Uuid, Uuid, &[Uuid])],
    ) -> Result<Vec<Option<Uuid>>, ServiceError>;
}

fn _assert_object_safe_next_up_service(_: &dyn NextUpService) {}

/// Static lookup tables mapping item kinds to serialization targets.
///
/// Port of `IItemTypeLookup`. The C# read-only properties become getters (a
/// property with no setter is just a `fn(&self) -> _`); this keeps the trait
/// object-safe.
pub trait ItemTypeLookup: Send + Sync {
    /// The serialization target type names for music-related kinds.
    fn music_genre_types(&self) -> Vec<String>;

    /// The mapping of every [`BaseItemKind`] to its serialization target name.
    fn base_item_kind_names(&self) -> HashMap<BaseItemKind, String>;
}

fn _assert_object_safe_item_type_lookup(_: &dyn ItemTypeLookup) {}

#[cfg(test)]
mod tests {
    use super::{
        MediaAttachmentQuery, MediaStreamQuery, NextUpEpisodeBatchResult, NextUpEpisodeUserData,
        PlayedAndTotal, PlaylistMembers,
    };
    use ferrofin_db::entities::base_items::BaseItemEntity;

    #[test]
    fn entry_rows_repeat_a_shared_row_in_link_order() {
        let row = |id: &str| BaseItemEntity {
            id: id.to_owned(),
            ..BaseItemEntity::default()
        };
        let members = PlaylistMembers {
            items: vec![row("a"), row("b"), row("unused")],
            entries: vec![1, 0, 1, 1, 9],
        };
        let ids: Vec<String> = members
            .into_entry_rows()
            .into_iter()
            .map(|row| row.id)
            .collect();
        // An index past the rows names no row and is skipped.
        assert_eq!(ids, ["b", "a", "b", "b"]);

        // Each row at most once, in row order: the rows stay where they are.
        let members = PlaylistMembers {
            items: vec![row("a"), row("b"), row("c")],
            entries: vec![0, 2, 9],
        };
        let ids: Vec<String> = members
            .into_entry_rows()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn played_and_total_defaults_to_zero() {
        let pt = PlayedAndTotal::default();
        assert_eq!(pt.played, 0);
        assert_eq!(pt.total, 0);
    }

    #[test]
    fn stream_and_attachment_queries_default_to_no_filters() {
        let s = MediaStreamQuery::default();
        assert!(s.stream_type.is_none());
        assert!(s.index.is_none());
        let a = MediaAttachmentQuery::default();
        assert!(a.index.is_none());
    }

    #[test]
    fn next_up_batch_result_defaults_are_empty() {
        let r = NextUpEpisodeBatchResult::default();
        assert!(r.last_watched.is_none());
        assert!(r.next_up.is_none());
        assert!(r.specials.is_empty(), "{:?}", r.specials);
        assert!(r.user_data.is_empty());
        let ud = NextUpEpisodeUserData::default();
        assert!(!ud.played);
        assert_eq!(ud.playback_position_ticks, 0);
        assert!(ud.last_played_date.is_none());
        assert!(ud.played_versions.is_empty(), "{ud:?}");
    }
}
