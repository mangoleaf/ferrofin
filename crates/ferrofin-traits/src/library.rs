//! Library-layer **manager** traits — the orchestration seam.
//!
//! Port of the `ILibraryManager` / `IUser*Manager` / `IMediaSourceManager` /
//! `ISearchManager` / `IMusicManager` / `ILibraryMonitor` /
//! `ISimilarItemsManager` interfaces in `MediaBrowser.Controller.Library`.
//! Managers coordinate business logic and delegate raw row access to the
//! [`crate::persistence`] repositories.
//!
//! Port rules applied throughout:
//! - The C# `BaseItem`/`Folder`/`Video`/`User` OOP domain hierarchy is **not**
//!   ported. Identity arguments become [`uuid::Uuid`]; items returned from a
//!   query become [`BaseItemEntity`] rows; user arguments become [`UserEntity`]
//!   rows; DTO-shaped results reuse `ferrofin-model` DTOs.
//! - Method **overloads** collapse to a single method (e.g. the many
//!   `GetItemList` overloads become one `get_item_list`).
//! - Resolver/path/sort/named-view/OOP-tree methods that only make sense with
//!   the un-ported domain tree (`ResolvePath`, `GetArtist`, `Sort`,
//!   `GetNamedView`, `ParseName`, …) are dropped here; they resurface as
//!   `ferrofin-core` free functions in Wave 6.
//! - `Task<T>` becomes `async fn -> Result<T, ServiceError>`; `IProgress` /
//!   `CancellationToken` are dropped for v1.
//!
//! Every trait is object-safe and carries a `_assert_object_safe_*` assertion,
//! because `AppState` stores each behind `Arc<dyn _>`.

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo, UserConfiguration};
use ferrofin_model::data::{BaseItemKind, CollectionType};
use ferrofin_model::dto::{
    ItemCounts, MediaSourceInfo, NameIdPair, RecommendationType, SortOrder, UpdateUserItemDataDto,
    UserDto, UserItemDataDto,
};
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::entities::{ImageType, MediaStreamType, MetadataField};
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_model::media_info::LiveStreamRequest;
use ferrofin_model::querying::{QueryFiltersLegacy, QueryResult};
use ferrofin_model::search::{SearchHint, SearchQuery};
use ferrofin_model::users::{ForgotPasswordResult, PinRedeemResult, UserPolicy};
use uuid::Uuid;

use crate::error::ServiceError;
use crate::options::{
    DeleteOptions, DtoOptions, InternalItemsQuery, InternalPeopleQuery, ItemImageInfo,
};
use crate::persistence::ItemWithCounts;
use crate::providers::MetadataRefreshOptions;

/// Where a scan reports how far it got, in percent (0–100) — the
/// `IProgress<double>` a scheduled task hands its work.
pub type ScanProgressSink = std::sync::Arc<dyn Fn(f64) + Send + Sync>;

/// Why a library scan runs — the request that started it: the `trigger` field
/// of its `library_scan` span and log lines (`docs/conventions/LOGGING.md`'s
/// vocabulary) and the bounded `trigger` label of the library-scan metrics
/// (`contrib/metrics/README.md`). A label only: requests that coalesce into
/// one scan run as one, under the trigger of the request that scan runs as —
/// the queued request the later ones joined, or a queued full scan that took
/// over the pending requests it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScanTrigger {
    /// A request over the API: `POST /Library/Refresh`, an item's or a
    /// folder's refresh, a library change, and the "Scan Media Library" task
    /// started from the dashboard ("Scan All Libraries").
    Api,
    /// The "Scan Media Library" task's own interval, daily or weekly trigger.
    Schedule,
    /// The "Scan Media Library" task's startup trigger.
    Startup,
    /// The filesystem watcher (real-time monitoring).
    Watcher,
    /// An *arr webhook: `POST /Library/Series/Added`, `/Library/Series/Updated`,
    /// `/Library/Movies/Added`, `/Library/Movies/Updated`,
    /// `/Library/Media/Updated`.
    Webhook,
}

impl ScanTrigger {
    /// Every trigger, in a fixed order (the metric label set).
    pub const ALL: [Self; 5] = [
        Self::Api,
        Self::Schedule,
        Self::Startup,
        Self::Watcher,
        Self::Webhook,
    ];

    /// The trigger's name in logs, spans and metric labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Schedule => "schedule",
            Self::Startup => "startup",
            Self::Watcher => "watcher",
            Self::Webhook => "webhook",
        }
    }

    /// The scan trigger of a scheduled-task run started by `trigger` (the
    /// task registry's `api` / `schedule` / `startup`, or `library_change`
    /// for a "Scan Media Library" run a library change queued, which is a
    /// request over the API). Anything else — a run with no recorded
    /// trigger — is the task's own schedule.
    #[must_use]
    pub fn from_task_trigger(trigger: &str) -> Self {
        match trigger {
            "api" | "library_change" => Self::Api,
            "startup" => Self::Startup,
            _ => Self::Schedule,
        }
    }
}

impl std::fmt::Display for ScanTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a queued refresh scan covers — the item-less stand-in for the
/// `Folder` a C# refresh validates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanTarget {
    /// Every library (`RootFolder.ValidateChildren`).
    All,
    /// One library, by its CollectionFolder id
    /// (`ProviderManager.RefreshCollectionFolderChildren`).
    Library(Uuid),
    /// The items at or under these filesystem paths — a folder's subtree
    /// (`Folder.ValidateChildren` on a series, season, album…). Rows under
    /// the paths whose files are gone are removed.
    Paths(Vec<String>),
    /// The paths the library monitor reports as changed — the disk watcher
    /// and the *arr webhooks (`FileRefresher.ProcessPathChanges`). Each path
    /// refreshes the nearest existing item at or above it
    /// (`BaseItem.ChangedExternally`, a `Default` refresh) and validates that
    /// item's subtree: new items are created, the rows whose files are gone
    /// are removed. The folders above that item are carried for context
    /// only — never refreshed — and no library-wide closing pass runs.
    ///
    /// ACCEPTED DIVERGENCE (approved by the owner on 2026-09-27): Ferrofin
    /// keeps a series' `DateLastMediaAdded` current on a watcher event — the
    /// closing folder aggregate pass writes that one column of a context
    /// series when a new episode moves it — where upstream updates it only
    /// on the series' own refresh (`MetadataService.cs:404-411`), i.e. at
    /// the next library scan.
    Changed(Vec<String>),
    /// The file items at these paths refreshing themselves
    /// (`ProviderManager.RefreshSingleItem`, a non-folder's `RefreshItem`):
    /// a movie's, an episode's, a track's refresh, or an Identify of one. A
    /// file that is gone is never removed by it — upstream's item refresh
    /// deletes no item — and it runs no library-wide closing pass. It finds
    /// the item's extras in the folder it sits in again, as upstream's
    /// `RefreshedOwnedItems` → `RefreshExtras` does, and removes the stored
    /// ones whose files are gone.
    Items(Vec<String>),
    /// `ProviderManager.RefreshArtist`: the CHILDREN of `folders` — the
    /// artist folders the artist's credited albums sit under — and the
    /// artist itself (its own row, when it has a folder at `path`). The items
    /// of `folders` themselves, other artists, are not refreshed.
    Artist {
        /// The artist's id.
        id: Uuid,
        /// The artist's own folder, when it is folder-backed.
        path: Option<String>,
        /// The artist folders whose children are validated.
        folders: Vec<String>,
    },
}

/// A search match: an item id paired with a relevance score.
///
/// Port of `MediaBrowser.Controller.Library.SearchResult`; the C# `Guid ItemId`
/// becomes a [`Uuid`] and the `float Score` an [`f32`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchResult {
    /// The id of the matching item.
    pub item_id: Uuid,
    /// The relevance score; higher is more relevant.
    pub score: f32,
}

/// What the search providers found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchResults {
    /// The candidates, best score first.
    pub results: Vec<SearchResult>,
    /// Whether nothing but virtual items, which the providers leave out,
    /// matches the query. `false` whenever `results` is empty for another
    /// reason: a provider failed, the term or the limit asks for nothing, or a
    /// match was left out.
    pub none_match: bool,
}

/// What the search providers are asked for.
///
/// Port of `MediaBrowser.Controller.Library.SearchProviderQuery` (v12.4): the
/// term with the type, media type and parent scope a caller searches in, and
/// the user whose access bounds the candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchProviderQuery {
    /// The term as the caller sent it (`SearchTerm`); the providers trim it
    /// and strip its diacritics.
    pub search_term: String,
    /// The user whose libraries and restrictions bound the candidates
    /// (`UserId`); `None`, or an id no user has, bounds nothing.
    pub user_id: Option<Uuid>,
    /// Only items of these kinds (`IncludeItemTypes`); empty for any.
    pub include_item_types: Vec<BaseItemKind>,
    /// No items of these kinds (`ExcludeItemTypes`), read only when
    /// `include_item_types` is empty.
    pub exclude_item_types: Vec<BaseItemKind>,
    /// Only items of these media types (`MediaTypes`); empty for any.
    pub media_types: Vec<ferrofin_model::data::MediaType>,
    /// The most candidates to return (`Limit`); `None` asks for the
    /// provider's default of 100.
    pub limit: Option<i32>,
    /// Only items whose parent or ancestor this is (`ParentId`); `None` or the
    /// nil id for any.
    pub parent_id: Option<Uuid>,
}

/// A recommendation category derived from a baseline item.
///
/// Port of `MediaBrowser.Controller.Library.SimilarItemsRecommendation`; the
/// domain `IReadOnlyList<BaseItem>` becomes `Vec<BaseItemEntity>`.
#[derive(Debug, Clone)]
pub struct SimilarItemsRecommendation {
    /// The display name of the baseline item.
    pub baseline_item_name: String,
    /// An identifier for the recommendation category.
    pub category_id: Uuid,
    /// The recommendation type.
    pub recommendation_type: RecommendationType,
    /// The similar items, ordered by relevance.
    pub items: Vec<BaseItemEntity>,
}

/// Whether an image type permits an item to hold more than one image of that
/// type — the only types whose ordering can be changed.
///
/// Port of `BaseItem.AllowsMultipleImages`: `true` for [`ImageType::Backdrop`]
/// and [`ImageType::Chapter`], `false` otherwise.
#[must_use]
pub fn image_type_allows_multiple(image_type: ImageType) -> bool {
    matches!(image_type, ImageType::Backdrop | ImageType::Chapter)
}

/// Applies a `/Years` sort order to the distinct year list.
///
/// Port of `_libraryManager.Sort(extractedItems, user, RequestHelpers.GetOrderBy(
/// sortBy, sortOrder))` in `YearsController.GetYears`, restricted to the keys a
/// `Year` item can actually be ordered by. Upstream sorts full `Year` entities,
/// whose orderable state is only their name/`SortName` (`"0000002020"`) and
/// `ProductionYear` — all three collapse to the numeric year — plus `Random`,
/// which C# implements as `OrderBy(_ => Guid.NewGuid())` and which is
/// reproduced here with the same construct.
///
/// An empty `order_by` is a no-op, exactly as upstream: `GetOrderBy` returns
/// `Array.Empty<...>()` for an absent `sortBy` and `LibraryManager.Sort` then
/// returns its input untouched. Any other key leaves the order alone rather
/// than inventing one — a `Year` carries no runtime, rating or play state to
/// sort on.
fn sort_years(years: &mut Vec<i32>, order_by: &[(ItemSortBy, SortOrder)]) {
    let Some((key, order)) = order_by.first().copied() else {
        return;
    };
    match key {
        ItemSortBy::SortName
        | ItemSortBy::Name
        | ItemSortBy::ProductionYear
        | ItemSortBy::PremiereDate
        | ItemSortBy::Default => {
            years.sort_unstable();
            if order == SortOrder::Descending {
                years.reverse();
            }
        }
        ItemSortBy::Random => {
            // C# `ItemSortBy.Random` => `OrderBy(i => Guid.NewGuid())`.
            let mut keyed: Vec<(Uuid, i32)> = years.iter().map(|y| (Uuid::new_v4(), *y)).collect();
            keyed.sort_unstable_by_key(|(k, _)| *k);
            if order == SortOrder::Descending {
                keyed.reverse();
            }
            *years = keyed.into_iter().map(|(_, y)| y).collect();
        }
        _ => {}
    }
}

/// Orchestrates the item library: queries, counts, people, genres, deletion.
///
/// Port of `ILibraryManager` (the object-safe, domain-tree-free subset). The
/// resolver/path/sort/named-view methods are intentionally omitted — they
/// depend on the un-ported C# `BaseItem` hierarchy and become `ferrofin-core`
/// free functions in Wave 6.
#[async_trait]
pub trait LibraryManager: Send + Sync {
    /// Gets a single item row by id, or `None` if it does not exist.
    async fn get_item_by_id(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError>;

    /// Resolves an item as a user, returning `None` when it is missing or hidden.
    /// A user-less request retains raw lookup semantics (for example API keys).
    /// Storage and policy evaluation failures remain errors, never invisibility.
    async fn get_item_by_id_for_user(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        let Some(item) = self.get_item_by_id(id).await? else {
            return Ok(None);
        };
        if let Some(user) = user
            && !self.is_item_visible_standalone(&item, user).await?
        {
            return Ok(None);
        }
        Ok(Some(item))
    }

    /// [`Self::get_item_by_id_for_user`], with the rows its visibility check read: the
    /// item's chain through `ParentId`, `OwnerId`, `ChannelId`, `SeasonId` and `SeriesId`,
    /// item included, as [`Self::get_item_by_id`] returns them. A caller that wants a row
    /// of that chain, such as a season's series, takes it from here instead of reading
    /// it again, and reads it only when it is absent. The chain's order is unspecified,
    /// and it is empty when the check read none: a user-less request, and this default.
    async fn get_item_by_id_for_user_with_chain(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
    ) -> Result<Option<(BaseItemEntity, Vec<BaseItemEntity>)>, ServiceError> {
        Ok(self
            .get_item_by_id_for_user(id, user)
            .await?
            .map(|item| (item, Vec::new())))
    }

    /// `BaseItem.ContainingFolderPath`: the folder a folder content-type
    /// override for `item` is keyed on. That is the item's own path for a
    /// folder, a disc rip that is no placeholder and a by-name item, a
    /// playlist file's directory, and the directory of its file (of the first
    /// part, for a stack) otherwise. `None` for an item without a path.
    ///
    /// The default knows only folders and files.
    async fn containing_folder_path(&self, item: &BaseItemEntity) -> Option<String> {
        let path = item.path.as_deref()?;
        if item.is_folder {
            return Some(path.to_owned());
        }
        std::path::Path::new(path)
            .parent()
            .and_then(std::path::Path::to_str)
            .map(str::to_owned)
    }

    /// `LibraryManager.GetInheritedContentType(item)`: the collection type of
    /// the library `item`'s top folder belongs to, else the configured type
    /// ([`Self::get_configured_content_type`]) of the parent farthest from
    /// `item` that has one.
    ///
    /// The default finds none, for a seam without libraries.
    async fn get_inherited_content_type(
        &self,
        _item: &BaseItemEntity,
    ) -> Result<Option<CollectionType>, ServiceError> {
        Ok(None)
    }

    /// `LibraryManager.GetConfiguredContentType(item)`: a library's own
    /// collection type for its `CollectionFolder`, else the folder
    /// content-type override (`ServerConfiguration.ContentTypes`) naming
    /// `item`'s [`containing folder`](Self::containing_folder_path) exactly.
    ///
    /// The default finds none, for a seam without a configuration.
    async fn get_configured_content_type(
        &self,
        _item: &BaseItemEntity,
    ) -> Result<Option<CollectionType>, ServiceError> {
        Ok(None)
    }

    /// The [`InternalPeopleQuery::access_filter`] for `user`: `None` when
    /// nothing is hidden from them (`PersonsController.BuildAccessFilter`).
    /// Managers must supply policy evaluation; the default fails closed.
    async fn build_access_filter(
        &self,
        _user: &UserEntity,
    ) -> Result<Option<InternalItemsQuery>, ServiceError> {
        Err(ServiceError::backend("access filtering is not configured"))
    }

    /// `BaseItem.IsVisible`: the item's own policy, used by parent browse gates.
    /// Managers must supply policy evaluation; the default fails closed.
    async fn is_item_visible(
        &self,
        _item: &BaseItemEntity,
        _user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        Err(ServiceError::backend("item visibility is not configured"))
    }

    /// Applies the own-item IsVisible rule to a child set, preserving order.
    /// Concrete managers batch policy and hierarchy reads for Folder consumers.
    async fn filter_visible_items(
        &self,
        items: Vec<BaseItemEntity>,
        user: &UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let mut visible = Vec::with_capacity(items.len());
        for item in items {
            if self.is_item_visible(&item, user).await? {
                visible.push(item);
            }
        }
        Ok(visible)
    }

    /// `IsVisibleStandalone`: item, ancestor and library access with kind overrides.
    /// Managers must supply policy evaluation; the default fails closed.
    async fn is_item_visible_standalone(
        &self,
        _item: &BaseItemEntity,
        _user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        Err(ServiceError::backend(
            "standalone item visibility is not configured",
        ))
    }

    /// Returns existing, standalone-visible IDs in input order.
    /// Implementations can batch policy and hierarchy reads for queue checks.
    async fn get_visible_item_ids(
        &self,
        ids: &[Uuid],
        user: &UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let mut visible = Vec::new();
        for &id in ids {
            if self
                .get_item_by_id_for_user(id, Some(user))
                .await?
                .is_some()
            {
                visible.push(id);
            }
        }
        Ok(visible)
    }

    /// [`Self::get_visible_item_ids`] over rows the caller already holds:
    /// the standalone-visible ones, in input order, repeats kept. Concrete
    /// managers check the rows given instead of reading them again by id.
    async fn filter_visible_items_standalone(
        &self,
        mut items: Vec<BaseItemEntity>,
        user: &UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let ids: Vec<Uuid> = items
            .iter()
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect();
        let visible: std::collections::HashSet<Uuid> = self
            .get_visible_item_ids(&ids, user)
            .await?
            .into_iter()
            .collect();
        items.retain(|item| Uuid::parse_str(&item.id).is_ok_and(|id| visible.contains(&id)));
        Ok(items)
    }

    /// The ids of `ids` that pass the parental check for `user`, in input
    /// order: C# `BaseItem.IsParentalAllowed(user, skipAllowedTagsCheck: true)`,
    /// the rating, unrated and blocked-tag rules with no allowed-tags, folder
    /// or library access check. The DTO service filters a page's cast through
    /// it, as `AttachPeople` does with `Person.IsVisible(user)`, which always
    /// skips the allowed-tags check. For a user none of those rules applies to
    /// (no blocked tag, rating limit or blocked unrated category) an
    /// implementation may return `ids` unread, so an id naming no item is
    /// dropped only when a rule applies. The default applies the stricter
    /// standalone check ([`Self::get_visible_item_ids`]), so an
    /// implementation that does not override it never shows a person the user
    /// may not see.
    async fn get_parentally_allowed_item_ids(
        &self,
        ids: &[Uuid],
        user: &UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        self.get_visible_item_ids(ids, user).await
    }

    /// Resolve the distinct physical owners whose extras an item presents.
    /// Concrete managers batch movie-version links and grouped-series folders.
    async fn get_extra_owner_ids_batch(
        &self,
        items: &[BaseItemEntity],
    ) -> Result<std::collections::HashMap<Uuid, Vec<Uuid>>, ServiceError> {
        Ok(items
            .iter()
            .filter_map(|item| {
                let id = Uuid::parse_str(&item.id).ok()?;
                Some((id, vec![id]))
            })
            .collect())
    }

    /// Gets the image rows attached to an item.
    ///
    /// Port of the `BaseItem.ImageInfos` accessor the image controllers read
    /// before serving or projecting an item's images; the concrete manager
    /// delegates to [`ItemRepository::get_image_infos`](crate::persistence::ItemRepository::get_image_infos).
    /// An item with no images yields an empty vector.
    ///
    /// The default is the no-image fallback (an empty vector), so impls that do
    /// not store images — test doubles and managers without a persistence seam —
    /// compile unchanged; the concrete manager overrides it with the real read.
    async fn get_item_images(&self, item_id: Uuid) -> Result<Vec<ItemImageInfo>, ServiceError> {
        let _ = item_id;
        Ok(Vec::new())
    }

    /// [`Self::get_item_images`] in the same read as what the item decides about
    /// serving them; delegates to
    /// [`ItemRepository::get_image_infos_to_serve`](crate::persistence::ItemRepository::get_image_infos_to_serve).
    /// The default reads the images alone: nothing oriented, no Live TV owner,
    /// so a manager over Live TV items must override it.
    ///
    /// # Errors
    ///
    /// [`ServiceError`] on a storage failure.
    async fn get_item_images_to_serve(
        &self,
        item_id: Uuid,
    ) -> Result<crate::options::ItemImagesToServe, ServiceError> {
        Ok(crate::options::ItemImagesToServe {
            images: self.get_item_images(item_id).await?,
            ..Default::default()
        })
    }

    /// The image of the item's `index`-th chapter, if it has one.
    ///
    /// Chapter thumbnails are not item image rows — they live on the chapter
    /// itself (`Chapters.ImagePath`, written by the "Extract Chapter Images"
    /// task), so serving one resolves through the chapter, exactly as
    /// `BaseItem.GetImageInfo(ImageType.Chapter, index)` does upstream.
    /// Defaults to `None` for implementations without chapters.
    async fn get_chapter_image(
        &self,
        item_id: Uuid,
        index: i32,
    ) -> Result<Option<ItemImageInfo>, ServiceError> {
        let _ = (item_id, index);
        Ok(None)
    }

    /// Reorders an item's images by swapping the two `image_type` images at
    /// `index1` and `index2`.
    ///
    /// Port of `BaseItem.SwapImagesAsync` (the fan-in target of
    /// `ImageController.UpdateItemImageIndex`): only image types that permit
    /// multiple images can be reordered — Backdrop and Chapter, per C#
    /// `AllowsMultipleImages` — so any other type is a
    /// [`ServiceError::InvalidInput`] (the controller's `400`). An index that is
    /// out of range is a no-op, mirroring C#'s "nothing to do" branch. The
    /// concrete manager delegates to
    /// [`ItemRepository::swap_item_images`](crate::persistence::ItemRepository::swap_item_images),
    /// or for a Chapter exchanges the two chapters' image files; a file or
    /// folder that is gone is a [`ServiceError::NotFound`].
    ///
    /// The default is a no-op so managers without a persistence seam (test
    /// doubles) compile unchanged; the concrete manager overrides it.
    ///
    /// # Errors
    ///
    /// [`ServiceError::InvalidInput`] when `image_type` does not allow multiple
    /// images, or [`ServiceError::Backend`] on a storage failure.
    ///
    /// Returns whether a swap happened, i.e. whether the caller owes the
    /// `ImageUpdate` repository save.
    async fn swap_images(
        &self,
        item_id: Uuid,
        image_type: ImageType,
        index1: i32,
        index2: i32,
    ) -> Result<bool, ServiceError> {
        if !image_type_allows_multiple(image_type) {
            return Err(ServiceError::invalid_input(
                "The change index operation is only applicable to backdrops and chapters",
            ));
        }
        let _ = (item_id, index1, index2);
        Ok(false)
    }

    /// Gets an item's ancestor rows, nearest parent first, walking the
    /// `ParentId` chain up to the root.
    ///
    /// Port of the `BaseItem.GetParents()` walk that `LibraryController.GetAncestors`
    /// consumes: starting from the item's parent, each row's [`parent_id`] is
    /// followed until it is absent or no longer resolves. The seed item itself is
    /// not included. A missing seed item yields [`None`] so the controller can map
    /// it to a `404`; a resolvable item with no parent yields an empty list.
    ///
    /// The default folds [`Self::get_item_by_id`], so every impl gets the walk for
    /// free. A `parent_id` that points back into the already-visited set is
    /// treated as the end of the chain, guarding against a cyclic `ParentId`.
    ///
    /// [`parent_id`]: ferrofin_db::entities::base_items::BaseItemEntity::parent_id
    async fn get_ancestors(
        &self,
        item_id: Uuid,
    ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
        let Some(item) = self.get_item_by_id(item_id).await? else {
            return Ok(None);
        };
        let mut ancestors = Vec::new();
        let mut seen = vec![item_id];
        let mut next = item
            .parent_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok());
        while let Some(parent_id) = next {
            if seen.contains(&parent_id) {
                break;
            }
            let Some(parent) = self.get_item_by_id(parent_id).await? else {
                break;
            };
            seen.push(parent_id);
            next = parent
                .parent_id
                .as_deref()
                .and_then(|p| Uuid::parse_str(p).ok());
            ancestors.push(parent);
        }
        Ok(Some(ancestors))
    }

    /// Gets the user root folder row — the synthetic top of the library tree
    /// that `Items/Root` (and the `itemId.IsEmpty()` fallbacks across the
    /// user-library controller) resolve to, or `None` if it has not been
    /// materialized.
    ///
    /// Port of `ILibraryManager.GetUserRootFolder`. Jellyfin lazily creates the
    /// [`BaseItemKind::UserRootFolder`] (directory + row at
    /// `DefaultUserViewsPath`) on first use; the concrete manager does the
    /// same through its root provisioner. This default resolves the single
    /// persisted `UserRootFolder` row (the first one, mirroring C#
    /// `FirstOrDefault`) via [`Self::get_item_list`] and reports `None` when
    /// absent — the behaviour of an implementation without a provisioner.
    async fn get_user_root_folder(&self) -> Result<Option<BaseItemEntity>, ServiceError> {
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::UserRootFolder],
            ..InternalItemsQuery::default()
        };
        Ok(self.get_item_list(&query).await?.into_iter().next())
    }

    /// Runs a query and returns a page of item rows plus the total count.
    async fn query_items(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError>;

    /// `UserView.GetItemsInternal` → `UserViewBuilder.GetUserItems`
    /// (`UserView.cs:96-109`) for a browse whose parent is the user view
    /// `view`: rewrites `query` as the view's builder runs it, and returns the
    /// kind the browse reports as its parent ([`InternalItemsQuery::parent_type`])
    /// and whether Folder's display policy applies
    /// ([`InternalItemsQuery::apply_folder_display_options`]). The folder a
    /// view shows is its `DisplayParentId`, else its `ParentId`. By `ViewType`:
    ///
    /// - a direct builder (`GetMovieMovies`, `GetTvSeries`, `GetBooks`, and
    ///   the other builders that select items without Folder's policy) sets
    ///   its own kinds, recursion, filters, order and limit, if it has any,
    ///   and reports the view itself, with no Folder policy;
    ///   `GetMovieCollections` clears the parent and reports none;
    /// - a `movies` or `tvshows` view browsed recursively runs Folder's
    ///   recursive query, with the view's default kinds when the request
    ///   names none, and reports the kind of the folder it shows (the view's
    ///   own when there is none), with Folder policy. Browsed without
    ///   `recursive` it is left as asked and reports itself, with no Folder
    ///   policy: [`Self::query_items`] then lists its sub-views
    ///   (`GetMovieFolders`, `GetTvView`), as it lists a genres view's genre
    ///   views;
    /// - any other view reports the kind of the folder it shows, with Folder
    ///   policy unless that folder is a channel or in one. A non-recursive
    ///   browse, any browse of a Season, and any browse of a playlists folder
    ///   with no user (which lists its own children) moves `query` onto that
    ///   folder (`parent_id` and `parent_row`, clearing `user_root_children`);
    ///   any other recursive one stays on the view.
    ///   With no such folder, or one that is gone, the view is left as asked
    ///   and reports itself, with no Folder policy.
    ///
    /// The caller has checked that the user may open `view`. `GET /Items`
    /// runs this before the controller's own rewrites (the container re-root,
    /// the playlists and library defaults), which read what it leaves.
    ///
    /// Managers must supply the builders; the default fails closed.
    async fn apply_user_view_builder(
        &self,
        query: &mut InternalItemsQuery,
        view: &BaseItemEntity,
    ) -> Result<(Option<BaseItemKind>, bool), ServiceError> {
        let _ = (query, view);
        Err(ServiceError::backend(
            "user view browsing is not configured",
        ))
    }

    /// Returns just the ids of the items matching the query.
    async fn get_item_ids(&self, query: &InternalItemsQuery) -> Result<Vec<Uuid>, ServiceError>;

    /// Returns the full (unpaginated) list of item rows matching the query.
    async fn get_item_list(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// [`Self::get_item_list`]'s rows with only the columns a season's episode
    /// filter and its sorts read
    /// ([`ItemRepository::get_episode_order_rows`](crate::persistence::ItemRepository::get_episode_order_rows));
    /// this default returns the full rows.
    ///
    /// # Errors
    /// Propagates the repository failure.
    async fn get_episode_order_rows(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.get_item_list(query).await
    }

    /// Returns the latest item rows for the given collection type.
    async fn get_latest_item_list(
        &self,
        query: &InternalItemsQuery,
        collection_type: CollectionType,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Updates the given item rows under a parent.
    async fn update_items(
        &self,
        items: &[BaseItemEntity],
        parent_id: Option<Uuid>,
    ) -> Result<(), ServiceError>;

    /// Replaces an item's whole external-id set (`BaseItemProviders`) with
    /// `provider_ids`.
    ///
    /// The write behind C# `ItemUpdateController.UpdateItem`'s
    /// `item.SetProviderIds(request.ProviderIds)` (v12.4
    /// `Jellyfin.Api/Controllers/ItemUpdateController.cs:435-438`): an
    /// **assignment**, so a key the request omits is removed, not merged. Each
    /// pair goes through `TrySetProviderId`: trimmed, dropped when blank, when
    /// its name holds `=` or when the id cannot belong to its provider, and a
    /// known provider's name stored in its canonical spelling. The pairs are
    /// taken in order, and of two spellings of one name (`OrdinalIgnoreCase`)
    /// the later one's value is kept, so a caller passes them in the request's
    /// document order.
    ///
    /// External ids live in their own table, not on [`BaseItemEntity`], so they
    /// cannot ride along with [`update_items`](Self::update_items) — hence a
    /// method of its own.
    ///
    /// The default is a no-op so the API-layer test doubles that implement this
    /// trait keep compiling; the real manager persists through the item
    /// repository. A double that asserts on this write overrides it.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the ids cannot be persisted.
    async fn update_item_provider_ids(
        &self,
        item_id: Uuid,
        provider_ids: &[(String, String)],
    ) -> Result<(), ServiceError> {
        let _ = (item_id, provider_ids);
        Ok(())
    }

    /// The external ids stored for each of `item_ids`, keyed by item: the
    /// batch read behind a plugin's page of items.
    ///
    /// The default answers an empty map so test doubles that implement this
    /// trait keep compiling; the real manager reads through its persistence
    /// seam.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the rows cannot be read.
    async fn provider_ids_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
        let _ = item_ids;
        Ok(std::collections::HashMap::new())
    }

    /// Saves only `item`'s rating: its `OfficialRating` and the parental score
    /// [`update_items`](Self::update_items) would re-derive from it, leaving
    /// the rest of the stored row as it is. A box set or playlist re-rated
    /// from its members (`BaseItem.UpdateRatingToItems`) saves through this,
    /// so the rest of a row it read earlier never overwrites a concurrent
    /// write — a share change to `Data` above all.
    ///
    /// The default is a no-op so the API-layer test doubles keep compiling;
    /// the real manager writes through the item repository.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the score cannot be derived or the row
    /// cannot be written.
    async fn update_item_rating(&self, item: BaseItemEntity) -> Result<(), ServiceError> {
        let _ = item;
        Ok(())
    }

    /// Tells the running library scan, if any, that `item_id` was just
    /// changed, so the scan keeps the change instead of saving over it what
    /// it read before. For a write that did not go through this manager (a
    /// playlist's), and for any change once the item's file (`playlist.xml`,
    /// an `.nfo`) is written: a scan that read the old file until then read
    /// it too early. Call it while the change still holds the item's metadata
    /// lock ([`ProviderManager::lock_item_metadata`]), under which the scan
    /// asks.
    ///
    /// The default is a no-op so the API-layer test doubles keep compiling;
    /// the real manager holds the scan's record of edits.
    ///
    /// [`ProviderManager::lock_item_metadata`]: crate::providers::ProviderManager::lock_item_metadata
    fn item_edited(&self, item_id: Uuid) {
        let _ = item_id;
    }

    /// The fields of an edit whose text the database cannot store
    /// ([`ItemPersistenceService::indexed_text_limit`]): `item` as the edit
    /// leaves it, its new credits and its new external ids. An edit with any is
    /// refused before the first of its writes.
    ///
    /// The default finds none: SQLite stores a text of any length.
    ///
    /// [`ItemPersistenceService::indexed_text_limit`]: crate::persistence::ItemPersistenceService::indexed_text_limit
    fn texts_too_long(
        &self,
        item: &BaseItemEntity,
        people: &[ferrofin_db::entities::base_items::PeopleEntity],
        provider_ids: &[(String, String)],
    ) -> Vec<&'static str> {
        let _ = (item, people, provider_ids);
        Vec::new()
    }

    /// The locked metadata fields (upstream's `BaseItem.LockedFields`) of
    /// each of `item_ids`; an item with none is absent.
    ///
    /// The default knows of no locks, so the API-layer test doubles keep
    /// compiling; the real manager reads `BaseItemMetadataFields`.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the fields cannot be read.
    async fn get_locked_fields_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<MetadataField>>, ServiceError> {
        let _ = item_ids;
        Ok(std::collections::HashMap::new())
    }

    /// Replaces an item's locked-field set — the write behind
    /// `ItemUpdateController.UpdateItem`'s `item.LockedFields =
    /// request.LockedFields`. `field_ids` are `MetadataField` values as the
    /// client sent them, an unknown one included (upstream stores it too). Like the external ids, the set lives in its
    /// own table, so it cannot ride along with
    /// [`update_items`](Self::update_items).
    ///
    /// The default is a no-op (for test doubles).
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] if the set cannot be persisted.
    async fn update_item_locked_fields(
        &self,
        item_id: Uuid,
        field_ids: &[i32],
    ) -> Result<(), ServiceError> {
        let _ = (item_id, field_ids);
        Ok(())
    }

    /// Deletes an item, honoring the given [`DeleteOptions`]. The core
    /// implementation holds the item's refresh
    /// ([`ProviderManager::lock_item_refresh`]) and then its metadata
    /// ([`ProviderManager::lock_item_metadata`]) from before it reads the row
    /// until the delete is done, so a refresh that loaded the row first
    /// cannot save the deleted item back or write its images again.
    ///
    /// [`ProviderManager::lock_item_refresh`]: crate::providers::ProviderManager::lock_item_refresh
    /// [`ProviderManager::lock_item_metadata`]: crate::providers::ProviderManager::lock_item_metadata
    async fn delete_item(&self, id: Uuid, options: &DeleteOptions) -> Result<(), ServiceError>;

    /// Merges several videos into one version group.
    ///
    /// Port of `VideosController.MergeVersions`: picks a primary version among
    /// `ids` (preferring one that already owns multiple sources, else the best by
    /// video type / resolution; one so picked that is a version of a video
    /// heading its group in the same library gives way to that video, a
    /// Ferrofin rule) and links every other supplied id to it by
    /// setting its `PrimaryVersionId`, which also writes its link row. Their
    /// playlist and collection entries move to the primary, and so do their own
    /// versions. Once every link is written, each video that changed, then the
    /// primary, is stamped and announced
    /// ([`ItemPersistenceService::touch_item_updated`]), so open clients are
    /// told; a merge that finds every video linked already does so for all of
    /// the primary's merged versions, so one that linked them all and then
    /// failed to save them can be asked for again. Returns
    /// [`ServiceError::InvalidInput`] when fewer than two resolvable videos are
    /// supplied, a repeated id counted each time it is named; one video named
    /// twice is only saved.
    ///
    /// [`ItemPersistenceService::touch_item_updated`]: crate::persistence::ItemPersistenceService::touch_item_updated
    ///
    /// The default implementation reports the operation as unsupported, so a
    /// manager that does not persist version groups need not override it; the
    /// concrete `FerrofinLibraryManager` does.
    async fn merge_versions(&self, ids: &[Uuid]) -> Result<(), ServiceError> {
        let _ = ids;
        Err(ServiceError::backend("merge_versions not supported"))
    }

    /// Removes the alternate-version links of a video (and of its whole group).
    ///
    /// Port of `VideosController.DeleteAlternateSources`: resolves the item's
    /// primary version, then clears the `PrimaryVersionId` pointer on every
    /// item linked to it and on the primary, so each becomes a standalone
    /// version again, and then stamps and announces each
    /// ([`ItemPersistenceService::touch_item_updated`]), so clients are told.
    /// The primary is also saved when there was nothing to split.
    /// Returns [`ServiceError::NotFound`] when the item does not exist, or when
    /// it stands for a primary that is missing or no video.
    ///
    /// The default implementation reports the operation as unsupported (see
    /// [`merge_versions`](Self::merge_versions)); `FerrofinLibraryManager` overrides
    /// it.
    ///
    /// [`ItemPersistenceService::touch_item_updated`]: crate::persistence::ItemPersistenceService::touch_item_updated
    async fn remove_alternate_sources(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let _ = item_id;
        Err(ServiceError::backend(
            "remove_alternate_sources not supported",
        ))
    }

    /// The other parts of a stacked video, ordered by `SortName`.
    ///
    /// Port of `Video.GetAdditionalParts(user)` (`Video.cs:492-498`): one
    /// `Video` item per path in the video's `AdditionalParts` (its id derived
    /// from the path as a `Video`'s), those that exist and — with a user —
    /// that the user may see (parental rating and tags). Empty for a video
    /// that is not stacked, and for any other item.
    ///
    /// The default implementation reports the operation as unsupported (see
    /// [`merge_versions`](Self::merge_versions)); `FerrofinLibraryManager`
    /// overrides it.
    async fn get_additional_parts(
        &self,
        video: &BaseItemEntity,
        user: Option<&UserEntity>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let _ = (video, user);
        Err(ServiceError::backend("get_additional_parts not supported"))
    }

    /// Replaces `item`'s cast and crew with `people` when its kind credits
    /// any (`LibraryManager.UpdatePeople`, gated on `SupportsPeople`),
    /// creating the `Person` item each new name needs. The default writes
    /// nothing (stub and fake libraries).
    ///
    /// # Errors
    ///
    /// [`ServiceError`] on a storage failure.
    async fn update_people(
        &self,
        item: &BaseItemEntity,
        people: &[ferrofin_db::entities::base_items::PeopleEntity],
    ) -> Result<(), ServiceError> {
        let _ = (item, people);
        Ok(())
    }

    /// Gets the people rows attached to an item.
    async fn get_people(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<Vec<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError>;

    /// [`Self::get_people`] with the repository's total for the whole filtered
    /// set (C# `IPeopleRepository.GetPeople` returns a `QueryResult`). The
    /// default can only report the page it was handed; the concrete manager
    /// overrides it with the repository's count.
    async fn get_people_page(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<QueryResult<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError> {
        let people = self.get_people(query).await?;
        Ok(QueryResult::new(query.start_index, None, people))
    }

    /// Gets the credited people for a set of item ids at once, keyed by item —
    /// the batch form used to project a page of DTOs without a per-item
    /// `get_people`. The default loops the single-item form; the concrete manager
    /// overrides it.
    async fn get_people_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<Uuid, Vec<ferrofin_db::entities::base_items::PeopleEntity>>,
        ServiceError,
    > {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &id in item_ids {
            let people = self
                .get_people(&InternalPeopleQuery {
                    item_id: id,
                    ..InternalPeopleQuery::default()
                })
                .await?;
            map.insert(id, people);
        }
        Ok(map)
    }

    /// Gets the distinct people names matching a query.
    async fn get_people_names(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<Vec<String>, ServiceError>;

    /// Counts the items matching the query.
    async fn get_count(&self, query: &InternalItemsQuery) -> Result<i32, ServiceError>;

    /// Gets item counts grouped by kind for the query.
    async fn get_item_counts(&self, query: &InternalItemsQuery)
    -> Result<ItemCounts, ServiceError>;

    /// Gets genres with their item counts.
    async fn get_genres(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets studios with their item counts.
    async fn get_studios(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets artists with their item counts.
    async fn get_artists(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets music genres with their item counts.
    ///
    /// Port of `ILibraryManager.GetMusicGenres`. Unlike [`Self::get_genres`],
    /// this counts against the music-genre by-name kind, so the music-library
    /// browse (`GET /MusicGenres`) and the music-collection branch of
    /// `GET /Genres` resolve the same rows Jellyfin does.
    async fn get_music_genres(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// Gets album artists with their item counts.
    ///
    /// Port of `ILibraryManager.GetAlbumArtists`. Restricts the by-name artist
    /// rows to those referenced as *album* artists, backing
    /// `GET /Artists/AlbumArtists`.
    async fn get_album_artists(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<ItemWithCounts>, ServiceError>;

    /// The all-default by-name row C# stands in with when a slug lookup
    /// matches nothing — `item ??= new Genre()` in
    /// `GenresController.GetGenre` (identical on v10.11.8 and master, and the
    /// same line in `MusicGenresController`).
    ///
    /// It is why that route can never 404: the controller serializes a
    /// default-constructed entity, so the client gets a 200 whose `Id` is
    /// `Guid.Empty`, whose `LocationType` is `Virtual`, and which carries no
    /// `Name` or `Path` at all. Only the row `Type` distinguishes it.
    ///
    /// The default here cannot name the stored type (the kind → CLR-name table
    /// lives with the item repository), so the concrete manager overrides it.
    fn empty_by_name_item(&self, kind: BaseItemKind) -> BaseItemEntity {
        let _ = kind;
        BaseItemEntity {
            id: uuid::Uuid::nil().to_string().to_uppercase(),
            ..BaseItemEntity::default()
        }
    }

    /// Resolves the by-name item row of `kind` named `name` WITHOUT creating
    /// one when nothing matches.
    ///
    /// The non-materializing sibling of [`Self::get_named_item`]. C# splits the
    /// two the same way: `GetGenre`/`GetStudio` are `CreateItemByName<T>` and
    /// write, while `GenresController.GetItemFromSlugName` runs plain
    /// `GetItemList` queries and returns null on a miss — the slug branch must
    /// never mint a row for a name that was only a mis-spelling of a real one.
    async fn find_named_item(
        &self,
        kind: BaseItemKind,
        name: &str,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(None);
        }
        let query = InternalItemsQuery {
            name: Some(name.to_owned()),
            include_item_types: vec![kind],
            ..InternalItemsQuery::default()
        };
        Ok(self.get_item_list(&query).await?.into_iter().next())
    }

    /// Resolves a single by-name item (genre, studio, artist, person, year, …)
    /// of the given [`BaseItemKind`] by its name, or `None` when no such row
    /// exists — **materializing** it when it does not, for the kinds Jellyfin
    /// materializes.
    ///
    /// Port of `ILibraryManager`'s by-name resolvers (`GetGenre`, `GetStudio`,
    /// `GetArtist`, `GetMusicGenre`, `GetYear`), which are all
    /// `CreateItemByName<T>`: they create the metadata folder and persist the
    /// row as a side effect of the lookup, which is why those routes never 404
    /// upstream. `GetPerson` is the exception — a plain lookup on both trees
    /// (`LibraryManager.cs:958-968` on v10.11.8, `:1195-1205` on master) — so
    /// `Person` is not in the provisioned set. Use [`Self::find_named_item`]
    /// (or [`Self::get_named_item_ids`] for many names) where the lookup must
    /// not write.
    ///
    /// Matching is by cleaned name (Jellyfin's item-by-name id is derived from
    /// the name), delegating to [`Self::get_item_list`] filtered to `kind`; the
    /// first match wins, mirroring C# `FirstOrDefault`. The concrete manager
    /// reads a `Person` by the id its name derives instead, as `GetPerson`
    /// does, so spellings sharing a clean name are each their own person.
    async fn get_named_item(
        &self,
        kind: BaseItemKind,
        name: &str,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(None);
        }
        let query = InternalItemsQuery {
            name: Some(name.to_owned()),
            include_item_types: vec![kind],
            ..InternalItemsQuery::default()
        };
        Ok(self.get_item_list(&query).await?.into_iter().next())
    }

    /// Resolves the people matching `query` to their by-name `Person` item rows.
    ///
    /// Port of `ILibraryManager.GetPeopleItems` (Jellyfin 12.2): it sets
    /// [`must_have_item`](InternalPeopleQuery::must_have_item), fetches the
    /// credited people via [`Self::get_people_page`], then resolves each name to
    /// its `Person` [`BaseItemEntity`] (dropping any that no longer resolve, or
    /// that the access filter's user may not see), preserving the people
    /// query's paging. The total is the repository's, so
    /// it counts exactly the people a page can hand back. The default folds the
    /// calls so every impl gets it for free.
    async fn get_people_items(
        &self,
        query: &InternalPeopleQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        let query = InternalPeopleQuery {
            must_have_item: true,
            ..query.clone()
        };
        let page = self.get_people_page(&query).await?;
        let names: Vec<String> = page.items.into_iter().map(|p| p.name).collect();
        let items: Vec<BaseItemEntity> = self
            .get_named_items(BaseItemKind::Person, &names)
            .await?
            .into_iter()
            .flatten()
            .collect();
        // C# drops the people that fail `IsVisible(query.User)`. A person skips
        // the allowed-tags check and an item-by-name is never blocked as
        // unrated, so only a user with content restrictions — the one the
        // access filter exists for — can fail it.
        let items = match query.access_filter.as_ref().and_then(|f| f.user.as_ref()) {
            Some(user) => self.filter_visible_items(items, user).await?,
            None => items,
        };
        Ok(QueryResult::new(
            query.start_index,
            Some(page.total_record_count),
            items,
        ))
    }

    /// Batch form of [`Self::get_named_item`]: resolves each of `names` to its
    /// by-name item row of `kind`, returning one slot per input name in order
    /// (`None` where no row resolves), so callers can preserve their paging.
    ///
    /// The default loops [`Self::get_named_item`]; the concrete manager overrides
    /// it with a single `CleanName IN (…)` query — resolving a whole page of
    /// by-name items in one round-trip instead of N — and a page of people with the
    /// people repository's `GetPerson` reads by id
    /// ([`PeopleRepository::find_person_item_ids`](crate::persistence::PeopleRepository::find_person_item_ids)).
    async fn get_named_items(
        &self,
        kind: BaseItemKind,
        names: &[String],
    ) -> Result<Vec<Option<BaseItemEntity>>, ServiceError> {
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            out.push(self.get_named_item(kind, name).await?);
        }
        Ok(out)
    }

    /// Id-only batch form of [`Self::find_named_item`]: resolves each of
    /// `names` to the id of its existing by-name item row of `kind`, one slot
    /// per input name in order (`None` where no row resolves).
    ///
    /// It **never creates a row**: a name nothing matches stays `None`, where
    /// [`Self::get_named_items`] materializes the kinds Jellyfin creates by
    /// name. An implementation must keep it that way, because read paths rely
    /// on it (the DTO prefetch, and the `GET` name filters that resolve names
    /// to ids). For a row that exists it answers the id
    /// [`Self::get_named_items`] would.
    ///
    /// The DTO prefetch resolves a whole page's cast through this and reads
    /// nothing but the id, so the concrete manager overrides it with one
    /// two-column `CleanName IN (…)` query rather than a full item row per
    /// name, and for a `Person` with the people repository's id-only
    /// `GetPerson` reads. The default loops [`Self::find_named_item`].
    async fn get_named_item_ids(
        &self,
        kind: BaseItemKind,
        names: &[String],
    ) -> Result<Vec<Option<Uuid>>, ServiceError> {
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let row = self.find_named_item(kind, name).await?;
            out.push(row.and_then(|r| Uuid::parse_str(&r.id).ok()));
        }
        Ok(out)
    }

    /// Gets the library's production years, resolved to their by-name `Year`
    /// item rows, ordered by `query.order_by` and paged by
    /// `start_index`/`limit`.
    ///
    /// The reported total is the number of **distinct years**, captured before
    /// paging (C# `ibnItemsArray.Count`). Jellyfin only reaches that expression
    /// when `totalCount == -1`; with a user resolved it instead reports the
    /// out-param of `Folder.GetRecursiveChildren(user, query, out totalCount)`,
    /// which counts the underlying *media* items (559 for a 3-year fixture).
    /// That is an upstream bug — a paging total unrelated to the page — and is
    /// not ported.
    ///
    /// Port of `YearsController.GetYears`: Jellyfin walks the (localized) item
    /// tree, collects each item's distinct `ProductionYear`, and resolves each
    /// through `GetYear`, which creates the `Year` item when it does not exist
    /// yet. Here the distinct years come from [`Self::get_distinct_years`]
    /// over the same `query` and are resolved via [`Self::get_named_items`];
    /// the concrete manager creates a missing `Year` on that lookup, so each
    /// year resolves. Every distinct year is resolved before the paging, as
    /// `GetAllItems` runs each through `GetYear` before `Skip`/`Take`, so one
    /// call creates every year it counts. Only a `/Years` lookup creates one: a
    /// library scan writes no `Year` row, as upstream's does not. The default still
    /// drops a slot no implementation resolved (a fake without the
    /// provisioner), mirroring `.Where(i => i is not null)`.
    async fn get_years(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryResult<BaseItemEntity>, ServiceError> {
        let mut years = self.get_distinct_years(query).await?;
        years.retain(|y| *y > 0);
        // `.Distinct()` upstream; sorting first is what makes `dedup` total.
        //
        // Ascending is Ferrofin's RESTING order (no `sortBy`), and it is a
        // KNOWN DIVERGENCE, not parity — do not read the C# no-op as agreement.
        // Upstream's `GetAllItems` is
        // `items.Select(i => i.ProductionYear ?? 0).Where(i => i > 0).Distinct()`
        // (v10.11.8 YearsController.cs:220-227): LINQ `Distinct()` preserves
        // FIRST-OCCURRENCE order, so the resting order is the order years first
        // appear in `Folder.GetRecursiveChildren` — the in-memory folder walk.
        // `GetOrderBy` returning `Array.Empty` for an absent `sortBy` (and
        // `LibraryManager.Sort` then doing nothing) is what LEAVES that
        // enumeration order in place; it does not produce a sorted list.
        // Reproducing it would mean reproducing Jellyfin's BaseItem tree walk,
        // which Ferrofin does not have (see "There is no domain-object
        // hierarchy" in CLAUDE.md), so the order is a deterministic ascending
        // one. With `sortBy=SortName` the two agree exactly, including under
        // paging. TODO(parity, gl-970): open work item: order the years as
        // `LibraryManager.Sort` orders `Year` items, for every `sortBy` key.
        years.sort_unstable();
        years.dedup();
        sort_years(&mut years, &query.order_by);
        // C# captures `ibnItemsArray.Count` BEFORE `Skip`/`Take`, so the total
        // is the number of distinct years, not the size of the page.
        let total = i32::try_from(years.len()).unwrap_or(i32::MAX);
        let start = usize::try_from(query.start_index.unwrap_or(0).max(0)).unwrap_or(0);
        // Resolve every year in one query, then page: `GetYear` creates the
        // missing rows of the whole list before `Skip`/`Take` upstream.
        let names: Vec<String> = years.iter().map(ToString::to_string).collect();
        let page = self
            .get_named_items(BaseItemKind::Year, &names)
            .await?
            .into_iter()
            .skip(start);
        let items: Vec<BaseItemEntity> = match query.limit.filter(|l| *l >= 0) {
            Some(limit) => page
                .take(usize::try_from(limit).unwrap_or(usize::MAX))
                .flatten()
                .collect(),
            None => page.flatten().collect(),
        };
        Ok(QueryResult::new(query.start_index, Some(total), items))
    }

    /// Gets aggregated legacy query-filter values for the matching items.
    async fn get_query_filters_legacy(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<QueryFiltersLegacy, ServiceError>;

    /// Gets just the distinct production years of the matching items — the one
    /// facet [`Self::get_years`] uses.
    ///
    /// `/Years` used to read the whole legacy filter aggregate and keep only
    /// `.years`. That aggregate is four independent statements — distinct
    /// years, distinct official ratings, and a `MIN` over `ItemValues` for
    /// genres and for tags — so three of them were issued, run to completion,
    /// and dropped. Measured on the bench library that was 16.8 ms of the
    /// endpoint's 31.4 ms of SQL, and 3 of its 5 round trips.
    ///
    /// The default keeps the old behaviour for implementations that only have
    /// the aggregate (test fakes); the repository-backed one overrides it with
    /// the single `SELECT DISTINCT "ProductionYear"` statement.
    async fn get_distinct_years(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Vec<i32>, ServiceError> {
        Ok(self.get_query_filters_legacy(query).await?.years)
    }

    /// Gets the tag names of the matching items — the `Tags` facet of
    /// `GET /Items/Filters2`.
    ///
    /// Port of `ILibraryManager.GetTagNames` (Jellyfin 12.1+, v12.2
    /// `LibraryManager.cs:4203`): the `Tags` values (never `InheritedTags`) of
    /// the items the query matches, one per clean value (its smallest
    /// spelling), in value order. That is the legacy facet set's `tags`, which
    /// the default reads; the repository-backed manager overrides it with the
    /// one statement.
    async fn get_tag_names(&self, query: &InternalItemsQuery) -> Result<Vec<String>, ServiceError> {
        Ok(self.get_query_filters_legacy(query).await?.tags)
    }

    /// Gets the distinct language codes of the matching items' media streams of
    /// a given [`MediaStreamType`].
    ///
    /// Port of `ILibraryManager.GetMediaStreamLanguages(MediaStreamType,
    /// InternalItemsQuery)`, which backs the audio/subtitle language facets of
    /// `GET /Items/Filters2`. The distinct codes come from the query's matching
    /// items' streams; an empty language is normalized to `"und"` (undetermined)
    /// exactly as Jellyfin does.
    async fn get_media_stream_languages(
        &self,
        stream_type: MediaStreamType,
        query: &InternalItemsQuery,
    ) -> Result<Vec<String>, ServiceError>;

    /// Gets the distinct language codes for several stream types at once, keyed
    /// by type. The default loops [`Self::get_media_stream_languages`]; the
    /// concrete manager overrides it to resolve the item set once.
    async fn get_media_stream_languages_by_type(
        &self,
        stream_types: &[MediaStreamType],
        query: &InternalItemsQuery,
    ) -> Result<std::collections::HashMap<MediaStreamType, Vec<String>>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(stream_types.len());
        for &t in stream_types {
            map.insert(t, self.get_media_stream_languages(t, query).await?);
        }
        Ok(map)
    }

    /// Queues the scan of every library a library change ends with
    /// (`ILibraryManager.QueueLibraryScan`). The real manager runs it as a
    /// run of the "Scan Media Library" task, queued behind a running one
    /// (see [`run_requested_library_scans`](Self::run_requested_library_scans)).
    async fn queue_library_scan(&self) -> Result<(), ServiceError>;

    /// Queues a scan restricted to one library, for a library change that
    /// touches that library alone (it was added or renamed). `library_id` is the
    /// library's CollectionFolder id. Defaults to the full
    /// [`queue_library_scan`](Self::queue_library_scan) so existing
    /// implementations need no change; the real manager narrows the filesystem
    /// walk to that library's folders and runs it as the full one runs.
    async fn queue_library_scan_scoped(&self, _library_id: Uuid) -> Result<(), ServiceError> {
        self.queue_library_scan().await
    }

    /// Queues a scan of `target` whose items refresh with `options` — how
    /// `POST /Items/{itemId}/Refresh` refreshes anything with a path
    /// (`ProviderManager.RefreshItem`: a CollectionFolder refreshes its
    /// physical folders, any other folder validates its own children, both
    /// with the request's options, and a file item refreshes itself through
    /// the same metadata service — here the scan of its one path, with the
    /// scan's refresh decision, merge, probe, local readers and every
    /// metadata provider). The folders above a path-scoped target are not
    /// refreshed (their refresh modes are `None`), as upstream never
    /// refreshes a folder's ancestors. The other scan entry points refresh
    /// with the `MetadataRefreshOptions` constructor defaults.
    ///
    /// An item's, an artist's or a folder's refresh goes into the scan
    /// queue's priority lane: ahead of every queued scan, one after another,
    /// and — while a scan runs — inside that scan, a folder's only where the
    /// scan can leave the folder to it. A whole library's or every library's
    /// queues like a scan.
    ///
    /// The default refuses: a manager without a scanner cannot honour the
    /// options, and widening the request into a default full scan would
    /// silently do something else.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] from a manager with no scanner, or whatever
    /// queueing the scan surfaces.
    async fn queue_refresh_scan(
        &self,
        target: ScanTarget,
        options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        let _ = (target, options);
        Err(ServiceError::backend(
            "queue_refresh_scan needs a library scanner, which this library manager has none of",
        ))
    }

    /// [`queue_refresh_scan`](Self::queue_refresh_scan), returning only once
    /// the refresh has run — the refresh `POST /Items/RemoteSearch/Apply/{id}`
    /// awaits (`ProviderManager.RefreshFullItem`). It goes into the scan
    /// queue's priority lane, ahead of every queued scan. While a scan runs,
    /// a file item's refresh and an Identify are served inside it between two
    /// of its items, so they wait about one item (or a folder's refresh being
    /// served), never a whole library scan. Any other folder's refresh waits
    /// for that scan to end, unless it goes as far as the scan does. Returns
    /// `Ok(false)` when it was stopped before it finished (the server is
    /// shutting down).
    ///
    /// With `options.search_result` set, the items the scan covers are looked
    /// up by that chosen result (`MetadataService.ApplySearchResult`): their
    /// local readers are skipped and the result's provider ids, name and year
    /// pin the remote lookup, the fetcher it came from first. The item's own
    /// ids become the result's (`item.SetProviderIds`, the controller's half
    /// upstream) with the refresh's save of the item, so a refresh that fails
    /// leaves no half-applied ids.
    ///
    /// The default refuses, as [`queue_refresh_scan`](Self::queue_refresh_scan)'s does.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] from a manager with no scanner, or the scan
    /// failed.
    async fn run_refresh_scan(
        &self,
        target: ScanTarget,
        options: &MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        let _ = (target, options);
        Err(ServiceError::backend(
            "run_refresh_scan needs a library scanner, which this library manager has none of",
        ))
    }

    /// Queues `item`'s refresh with `options` and returns without waiting:
    /// `ProviderManager.QueueRefresh(item.Id, options, RefreshPriority.High)`,
    /// then the queue's `RefreshItem` or `RefreshArtist`
    /// (`ProviderManager.cs:1209-1290`). What the refresh covers:
    ///
    /// - a library (`CollectionFolder`) scans that library
    ///   (`RefreshCollectionFolderChildren`), the root or the aggregate
    ///   folder every library; the aggregate folder's also draws its own
    ///   image and the root's, and refreshes its `PlaylistsFolder` child and
    ///   every playlist in it;
    /// - any other folder with a path validates its own subtree, the folder
    ///   included (`ValidateChildren`), and a file item refreshes itself
    ///   (`RefreshSingleItem`) through the scan of its own path — both
    ///   through [`queue_refresh_scan`](Self::queue_refresh_scan), which
    ///   plans an item whose path no library location covers outside every
    ///   library, with default library options;
    /// - a music artist validates the children of the artist folders above
    ///   the albums credited to it, then refreshes itself (`RefreshArtist`);
    /// - an item with no file and no physical children (a box set, a
    ///   playlist, a view, a virtual season, a person, a genre, a studio, a
    ///   channel, a file with no top parent) refreshes through the
    ///   provider manager's queue at high priority.
    ///
    /// The default refuses: a manager without a scanner and a provider
    /// manager cannot run the refresh, and a silent no-op would look like
    /// one that ran.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] from a manager without them, or whatever
    /// reading the artist's albums or queueing the refresh surfaces.
    async fn queue_item_refresh(
        &self,
        item: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        let _ = (item, options);
        Err(ServiceError::backend(
            "queue_item_refresh needs a library scanner and a provider manager, which this library manager has none of",
        ))
    }

    /// Runs `item`'s own metadata refresh with `options` and returns once it
    /// has run: `item.RefreshMetadata(options, CancellationToken.None)`,
    /// which a caller awaits rather than queues. An item with a path of its
    /// own and a top parent refreshes through the scan of that path in the
    /// scan queue's priority lane ([`run_refresh_scan`](Self::run_refresh_scan)),
    /// outside every library when no location holds it; any
    /// other item is queued through the provider manager at high priority,
    /// and this returns once it is queued. A folder's children are not
    /// validated. Returns `Ok(false)` when the refresh was stopped before it
    /// finished (the server is shutting down).
    ///
    /// The default refuses, as [`queue_item_refresh`](Self::queue_item_refresh)'s does.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] from a manager without a scanner and a
    /// provider manager, or the refresh failed.
    async fn refresh_item_metadata(
        &self,
        item: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        let _ = (item, options);
        Err(ServiceError::backend(
            "refresh_item_metadata needs a library scanner and a provider manager, which this library manager has none of",
        ))
    }

    /// Runs Identify's refresh of `item` with `options` (which carry the
    /// chosen search result) and returns once it has run:
    /// `ProviderManager.RefreshFullItem`, `RefreshItem` without the queue.
    /// The item and, for a folder, its subtree refresh as
    /// [`queue_item_refresh`](Self::queue_item_refresh) says, through
    /// [`run_refresh_scan`](Self::run_refresh_scan) in the scan queue's
    /// priority lane; an artist known only by name refreshes only itself
    /// there, through the scanner; an item with no file of its own through
    /// [`ProviderManager::refresh_full_item`](crate::providers::ProviderManager::refresh_full_item).
    /// Returns `Ok(false)` when the refresh was stopped before it finished.
    ///
    /// The default refuses, as [`queue_item_refresh`](Self::queue_item_refresh)'s does.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] from a manager without a scanner and a
    /// provider manager, or the refresh failed.
    async fn refresh_full_item(
        &self,
        item: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> Result<bool, ServiceError> {
        let _ = (item, options);
        Err(ServiceError::backend(
            "refresh_full_item needs a library scanner and a provider manager, which this library manager has none of",
        ))
    }

    /// Runs a full library scan and returns only when it has FINISHED.
    ///
    /// The scheduled-task entry point, and the one place the difference from
    /// `queue_library_scan` matters. Upstream's "Scan Media Library" task is
    /// `await ValidateMediaLibraryInternal(progress, ct)`
    /// (v10.11.8 `RefreshMediaLibraryTask.ExecuteAsync`), so the task stays
    /// `Running` for the whole scan and its `LastExecutionResult` records the
    /// real duration. A task that queued the scan and returned would report
    /// itself finished in 0 ms with the scan still writing — which is what the
    /// dashboard, and anything that waits on the task, would then believe.
    ///
    /// `trigger` is why the task ran (its schedule, its startup trigger, or
    /// the dashboard over the API); the scan's span, log lines and metrics
    /// carry it. `progress`, when given, receives the scan's progress as it
    /// runs (upstream's `IProgress<double>`: the items take 0–96 %, the
    /// closing passes 96–100 %).
    ///
    /// Returns `Ok(true)` once the scan ran to its end, and `Ok(false)` when
    /// it was stopped before it finished or refused because scanning has
    /// shut down — upstream's `OperationCanceledException`, which the task
    /// records as `Cancelled`.
    ///
    /// Defaults to the queueing form so implementations with no scanner need no
    /// change; the real manager overrides it.
    ///
    /// # Errors
    ///
    /// The scan failed (or panicked), so the task records `Failed`.
    async fn run_library_scan(
        &self,
        trigger: ScanTrigger,
        progress: Option<ScanProgressSink>,
    ) -> Result<bool, ServiceError> {
        let _ = (trigger, progress);
        self.queue_library_scan().await.map(|()| true)
    }

    /// Runs the scans library changes asked for
    /// ([`queue_library_scan`](Self::queue_library_scan),
    /// [`queue_library_scan_scoped`](Self::queue_library_scan_scoped)) that
    /// no "Scan Media Library" run has started on, one after another, and
    /// returns only when they have FINISHED: that task's run for a library
    /// change, as upstream's `QueueLibraryScan` queues
    /// `RefreshMediaLibraryTask`. An added or renamed library's scan keeps
    /// its scope, that library alone, where upstream's task scans every
    /// library. Each scan takes an equal share of `progress`. Nothing is left to scan when a
    /// [`run_library_scan`](Self::run_library_scan) started after the changes.
    ///
    /// Returns as [`run_library_scan`](Self::run_library_scan) does.
    /// Defaults to a scan of every library; the real manager overrides it.
    ///
    /// # Errors
    ///
    /// A scan failed (or panicked), so the task records `Failed`: the first
    /// failure, once the other libraries' scans have run.
    async fn run_requested_library_scans(
        &self,
        progress: Option<ScanProgressSink>,
    ) -> Result<bool, ServiceError> {
        self.run_library_scan(ScanTrigger::Api, progress).await
    }

    /// Resolves once no scan that was told to stop is still running: at once
    /// unless the running scan was cancelled, otherwise when it has ended.
    ///
    /// For the "Scan Media Library" run. Its stop withdraws its wait
    /// ([`run_library_scan`](Self::run_library_scan)), and the scan it leaves
    /// ends at its next item: the run waits here for that, so it stays
    /// `Cancelling` until its scan has ended, as upstream's does until
    /// `ValidateMediaLibraryInternal` returns.
    ///
    /// A manager with no scanner runs no scan, so the default resolves at
    /// once.
    async fn stopped_scan_ended(&self) {}

    /// Whether a full library validation is running: upstream's
    /// `ILibraryManager.IsScanRunning`, which `ValidateMediaLibraryInternal`
    /// holds for the whole of a full scan (the "Scan Media Library" task,
    /// `POST /Library/Refresh`), its closing passes included. The library
    /// monitor's path-scoped scans, one library's or one folder's refresh and
    /// the item refreshes never enter that method upstream, so they do not
    /// count.
    ///
    /// The database-heavy maintenance work stands down while it holds: the
    /// "Optimize database" and "Refresh People" tasks skip their run, and
    /// `POST /Backup/Create` refuses.
    ///
    /// A manager with no scanner runs no scan, so the default is `false`.
    fn is_scan_running(&self) -> bool {
        false
    }

    /// Stops scanning for good, as the host tears down: cancels the running
    /// scan (it stops before its next item, the one in progress written
    /// whole), drops the queued ones, refuses new ones, and returns once no
    /// scan is running — before the database it writes to is closed or a
    /// backup restore replaces its tree.
    ///
    /// A manager with no scanner runs no scan, so the default has nothing to
    /// stop.
    async fn shutdown_scans(&self) {}
}

fn _assert_object_safe_library_manager(_: &dyn LibraryManager) {}

/// The three playback permissions a user's policy imposes on a media source.
///
/// The inputs to `MediaSourceManager`'s per-user overwrite (v10.11.8
/// Emby.Server.Implementations/Library/MediaSourceManager.cs:204-217): an
/// AUDIO item's `SupportsTranscoding` becomes
/// `EnableAudioPlaybackTranscoding`; a VIDEO item's becomes
/// `EnableVideoPlaybackTranscoding`, and its `SupportsDirectStream` becomes
/// `EnablePlaybackRemuxing`. Everything else (photos, books, unknown media)
/// is left as the source built it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlaybackPermissions {
    /// `PermissionKind.EnableVideoPlaybackTranscoding`.
    pub video_transcoding: bool,
    /// `PermissionKind.EnableAudioPlaybackTranscoding`.
    pub audio_transcoding: bool,
    /// `PermissionKind.EnablePlaybackRemuxing`.
    pub remuxing: bool,
}

impl From<&UserPolicy> for PlaybackPermissions {
    fn from(policy: &UserPolicy) -> Self {
        Self {
            video_transcoding: policy.enable_video_playback_transcoding,
            audio_transcoding: policy.enable_audio_playback_transcoding,
            remuxing: policy.enable_playback_remuxing,
        }
    }
}

/// The user permissions `BaseItem.CanDelete(user)`, `CanDownload(user)` and
/// `GetPlayAccess(user)` read, from [`UserDataManager::get_content_permissions`].
///
/// Upstream reads each with `user.HasPermission(PermissionKind.…)` and the
/// folder list with `user.GetPreferenceValues<Guid>(PreferenceKind.
/// EnableContentDeletionFromFolders)` (`BaseItem.cs:854-879`,
/// `BoxSet.cs:107-110`, `Playlist.cs:273-276`, `BaseItem.cs:902-905`).
// Each flag is one independent `Permissions` row, not a state to model.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentPermissions {
    /// `PermissionKind.IsAdministrator` — deletes any playlist and any
    /// collection. It grants nothing for ordinary media: an administrator
    /// without "Allow media deletion" cannot delete a movie, as upstream.
    pub is_administrator: bool,
    /// `PermissionKind.EnableMediaPlayback` — controls `PlayAccess`, including
    /// for administrators, who have no override for this permission.
    pub enable_media_playback: bool,
    /// `PermissionKind.EnableContentDeletion` — the dashboard's "Allow media
    /// deletion" (any library).
    pub enable_content_deletion: bool,
    /// `PermissionKind.EnableContentDownloading`.
    pub enable_content_downloading: bool,
    /// `PermissionKind.EnableCollectionManagement` — deletes collections.
    pub enable_collection_management: bool,
    /// `PreferenceKind.EnableContentDeletionFromFolders` — the dashboard's
    /// "Allow media deletion from" list: the libraries (`CollectionFolder`
    /// ids) the user may delete from without the global permission. Values
    /// that are not GUIDs are dropped.
    pub content_deletion_folders: Vec<Uuid>,
}

impl PlaybackPermissions {
    /// Applies the overwrite to one media source, for an item of `media_type`.
    ///
    /// Port of the `if (user is not null)` block shared by
    /// `GetStaticMediaSources` (:355-372) and `GetPlaybackMediaSources`
    /// (:204-217) — the same three lines, on the static and the dynamic
    /// sources respectively. `media_type` is `BaseItem.MediaType` ("Audio" /
    /// "Video"); any other value is upstream's implicit `else`, which touches
    /// nothing.
    pub fn apply(
        self,
        media_type: Option<&str>,
        source: &mut ferrofin_model::dto::MediaSourceInfo,
    ) {
        match media_type {
            Some("Audio") => source.supports_transcoding = self.audio_transcoding,
            Some("Video") => {
                source.supports_transcoding = self.video_transcoding;
                source.supports_direct_stream = self.remuxing;
            }
            _ => {}
        }
    }
}

/// What a [`UserManager::update_policy_guarded`] save changed that its caller
/// acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicySaved {
    /// The save disabled a user who was enabled, so their tokens are to be
    /// revoked (`UserController.UpdateUserPolicy`'s `RevokeUserTokens`).
    pub newly_disabled: bool,
}

/// What [`UserManager::apply_external_administrator`] did with the
/// administrator flag a sign-in reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminFlagOutcome {
    /// The user already had that flag; nothing was written.
    Unchanged,
    /// The user was promoted or demoted.
    Applied,
    /// The flag would have demoted the last administrator, so the user stays
    /// one.
    KeptLastAdministrator,
}

/// How [`UserManager::create_external_user`] sets up a user an outside
/// authentication provider creates at their first sign-in: what upstream's
/// LDAP plugin writes onto the new `User` before `UpdateUserAsync`
/// (jellyfin-plugin-ldapauth v24, `LdapAuthenticationProviderPlugin.Authenticate`),
/// and Ferrofin's own [`unusable_password`](Self::unusable_password).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExternalUserSetup {
    /// Saved as the user's `AuthenticationProviderId`, so their sign-ins go
    /// to that provider.
    pub authentication_provider_id: String,
    /// Saved as the user's `PasswordResetProviderId`.
    pub password_reset_provider_id: String,
    /// The `EnableAllFolders` permission.
    pub enable_all_folders: bool,
    /// The `EnabledFolders` preference, the library ids as given, stored as
    /// upstream's `SetPreference` stores them; `None` keeps the new user's
    /// empty one.
    pub enabled_folders: Option<Vec<String>>,
    /// Store the hash of a random secret no one keeps
    /// ([`unusable_password`](ferrofin_common::cryptography::unusable_password))
    /// as the user's password, in the default provider's format, so the user
    /// never has an empty password, whatever provider they later belong to.
    /// Single Sign-On sets it; LDAP, as upstream's plugin, does not.
    pub unusable_password: bool,
}

/// The state of the server a policy save is checked against: the user's
/// current policy flags and the counts `UserController.UpdateUserPolicy`
/// takes over all users.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyGuardState {
    /// The user is an administrator now (`PermissionKind.IsAdministrator`).
    pub was_administrator: bool,
    /// The user is disabled now (`PermissionKind.IsDisabled`).
    pub was_disabled: bool,
    /// How many users are administrators.
    pub administrators: i64,
    /// How many users are not disabled.
    pub enabled_users: i64,
}

/// `UserController.UpdateUserPolicy`'s three guards, in upstream's order: the
/// refusal message when saving `policy` would demote the last administrator,
/// disable an administrator, or disable the last enabled user; `None` when the
/// save may go ahead.
#[must_use]
pub fn policy_update_refusal(state: PolicyGuardState, policy: &UserPolicy) -> Option<&'static str> {
    if !policy.is_administrator && state.was_administrator && state.administrators == 1 {
        return Some("There must be at least one user in the system with administrative access.");
    }
    if policy.is_disabled && state.was_administrator {
        return Some("Administrators cannot be disabled.");
    }
    if policy.is_disabled && !state.was_disabled && state.enabled_users == 1 {
        return Some("There must be at least one enabled user in the system.");
    }
    None
}

/// Manages user accounts, authentication, and per-user policy/configuration.
///
/// Port of `IUserManager`. User rows are [`UserEntity`]; [`Self::get_user_dto`]
/// projects a row into the public [`UserDto`] (policy + configuration).
#[async_trait]
pub trait UserManager: Send + Sync {
    /// Gets all user rows.
    async fn get_users(&self) -> Result<Vec<UserEntity>, ServiceError>;

    /// Ensures at least one user exists (first-run bootstrap).
    async fn initialize(&self) -> Result<(), ServiceError>;

    /// Gets a user row by id, or `None`.
    async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError>;

    /// Gets the first available user row, or `None`.
    async fn get_first_user(&self) -> Result<Option<UserEntity>, ServiceError>;

    /// Gets a user row by name, or `None`.
    async fn get_user_by_name(&self, name: &str) -> Result<Option<UserEntity>, ServiceError>;

    /// Renames a user. The concrete manager then announces the rename, as
    /// upstream's `RenameUser` publishes `UserUpdatedEventArgs`: the user's
    /// sessions are sent `UserUpdated` and their devices re-checked, whoever
    /// called.
    async fn rename_user(
        &self,
        user_id: Uuid,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), ServiceError>;

    /// Persists changes to a user row.
    async fn update_user(&self, user: &UserEntity) -> Result<(), ServiceError>;

    /// The user write of `SessionManager.LogSessionActivity`
    /// (`SessionManager.cs:262-275`): stamps `user`'s `LastActivityDate` with
    /// `at`, never moving it backwards, and leaves the rest of the row as
    /// stored. Upstream saves the whole user (`UpdateUserAsync`) to change
    /// that one column.
    ///
    /// The default stamps nothing, so impls without a user store compile
    /// unchanged; the concrete manager overrides it.
    ///
    /// # Errors
    ///
    /// Whatever error the concrete write surfaces.
    async fn record_user_activity(
        &self,
        user: &UserEntity,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ServiceError> {
        let _ = (user, at);
        Ok(())
    }

    /// Creates a user with the given name and returns the new row.
    async fn create_user(&self, name: &str) -> Result<UserEntity, ServiceError>;

    /// Creates the first-run administrator `name` and returns the new row, as
    /// upstream's `InitializeAsync` creates its user (`UserManager.cs:745-772`):
    /// `IsAdministrator`, `EnableContentDeletion` and
    /// `EnableRemoteControlOfOtherUsers` are set on the new user before its one
    /// save, and no policy is saved after it. [`Self::initialize`] creates the
    /// same user under the host user's name.
    ///
    /// The default creates the user and then grants the three with
    /// [`Self::update_policy`], so impls without a store of their own compile
    /// unchanged; the concrete manager writes them with the user's other rows.
    ///
    /// # Errors
    ///
    /// [`ServiceError::InvalidInput`] for a name that is not valid or is
    /// already taken, or whatever the save surfaces.
    async fn create_first_admin(&self, name: &str) -> Result<UserEntity, ServiceError> {
        let user = self.create_user(name).await?;
        let user_id =
            Uuid::parse_str(&user.id).map_err(|error| ServiceError::backend(error.to_string()))?;
        let mut policy = self
            .get_user_dto(&user, None)
            .await?
            .policy
            .unwrap_or_default();
        policy.is_administrator = true;
        policy.enable_content_deletion = true;
        policy.enable_remote_control_of_other_users = true;
        self.update_policy(user_id, &policy).await?;
        Ok(user)
    }

    /// Creates a user `name` whose sign-ins belong to an outside
    /// authentication provider, set up as `setup` says, and returns the new
    /// row. Upstream's LDAP plugin calls `CreateUserAsync`, sets the provider
    /// ids and the folder access on the user, then saves it with
    /// `UpdateUserAsync`.
    ///
    /// The concrete manager writes the row and `setup`, the unusable password
    /// included, in one transaction. Created first and set up after, the
    /// account would for a moment be a local one without a password, which
    /// the built-in provider signs in with an empty password; upstream has
    /// that window. It also records the "User … has been created" activity
    /// entry, as `CreateUserAsync` does. The default creates the user, sets
    /// the unusable password with [`Self::change_password`], and then saves
    /// `setup` with [`Self::update_policy`], so impls without a store of
    /// their own compile unchanged.
    ///
    /// # Errors
    ///
    /// [`ServiceError::InvalidInput`] for a name that is not valid or is
    /// already taken, or whatever the save surfaces.
    async fn create_external_user(
        &self,
        name: &str,
        setup: &ExternalUserSetup,
    ) -> Result<UserEntity, ServiceError> {
        let user = self.create_user(name).await?;
        let user_id =
            Uuid::parse_str(&user.id).map_err(|error| ServiceError::backend(error.to_string()))?;
        if setup.unusable_password {
            // Still the default provider's user, which stores the hash.
            self.change_password(user_id, &ferrofin_common::cryptography::unusable_password())
                .await?;
        }
        let mut policy = self
            .get_user_dto(&user, None)
            .await?
            .policy
            .unwrap_or_default();
        policy
            .authentication_provider_id
            .clone_from(&setup.authentication_provider_id);
        policy
            .password_reset_provider_id
            .clone_from(&setup.password_reset_provider_id);
        policy.enable_all_folders = setup.enable_all_folders;
        if let Some(folders) = &setup.enabled_folders {
            policy.enabled_folders = folders
                .iter()
                .filter_map(|folder| Uuid::parse_str(folder).ok())
                .collect();
        }
        self.update_policy(user_id, &policy).await?;
        self.get_user_by_id(user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {user_id}")))
    }

    /// Deletes a user by id.
    async fn delete_user(&self, user_id: Uuid) -> Result<(), ServiceError>;

    /// Resets a user's password to empty: [`Self::change_password`] with an
    /// empty password.
    async fn reset_password(&self, user_id: Uuid) -> Result<(), ServiceError>;

    /// Changes a user's password.
    ///
    /// Once the password is saved the implementation writes the
    /// "Password has been changed" activity entry, as C# `ChangePassword`
    /// publishes `UserPasswordChangedEventArgs`, so callers write none.
    async fn change_password(&self, user_id: Uuid, new_password: &str) -> Result<(), ServiceError>;

    /// Authenticates a user by name/password, returning the row on success.
    ///
    /// The implementation may pace repeated failures (Ferrofin's login
    /// backoff): the call can wait up to its configured maximum delay before
    /// checking the password, and `Ok(None)` can also mean an attempt it
    /// refused without checking the password, answered like a wrong password.
    async fn authenticate_user(
        &self,
        username: &str,
        password: &str,
        remote_endpoint: &str,
        is_user_session: bool,
    ) -> Result<Option<UserEntity>, ServiceError>;

    /// Applies the account rules of a sign-in to `user`, whatever proved who
    /// they are: the account is not disabled, a client outside the local
    /// network (`remote_endpoint`) needs remote access, and the parental
    /// schedule allows the sign-in now. These are the checks upstream's
    /// `UserManager.AuthenticateUser` makes once a provider answered, in its
    /// order.
    ///
    /// [`Self::authenticate_user`] applies them before it counts a wrong
    /// password, so a disabled account is refused as disabled whatever
    /// password was sent. A caller that signs a user in without
    /// `authenticate_user` (the SSO flow) calls this itself before
    /// `SessionManager::authenticate_direct`, which does not apply the rules:
    /// Quick Connect signs in through it, and upstream's `AuthenticateDirect`
    /// applies none. The concrete manager logs each refusal's `login failed`
    /// warning with the rule's `reason`, so a caller need not log it again.
    ///
    /// No default body, so no implementation skips the rules unnoticed.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Forbidden`] with the message of the rule that refused,
    /// or whatever the reads surface.
    async fn ensure_sign_in_allowed(
        &self,
        user: &UserEntity,
        remote_endpoint: &str,
    ) -> Result<(), ServiceError>;

    /// Lists the available authentication providers.
    async fn get_authentication_providers(&self) -> Result<Vec<NameIdPair>, ServiceError>;

    /// Lists the enabled password-reset providers, the default first, then by
    /// name (`UserManager.GetPasswordResetProviders`).
    async fn get_password_reset_providers(&self) -> Result<Vec<NameIdPair>, ServiceError>;

    /// Starts a forgotten-password request (`POST /Users/ForgotPassword`,
    /// `UserManager.StartForgotPasswordProcess`).
    ///
    /// The account `entered_username` names, if any, picks the provider by its
    /// saved `PasswordResetProviderId`. An unknown name, a blank one, or a
    /// saved id naming no enabled provider goes to the built-in PIN-file
    /// provider. `is_in_network` is whether the request came from the local
    /// network.
    ///
    /// The default fails, so impls without a reset store compile unchanged;
    /// the concrete manager overrides it.
    ///
    /// # Errors
    ///
    /// Whatever the chosen provider surfaces (the PIN file cannot be written).
    async fn start_forgot_password_process(
        &self,
        entered_username: &str,
        is_in_network: bool,
    ) -> Result<ForgotPasswordResult, ServiceError> {
        let _ = (entered_username, is_in_network);
        Err(ServiceError::backend(
            "start_forgot_password_process is not wired on this UserManager",
        ))
    }

    /// Redeems a forgotten-password PIN (`POST /Users/ForgotPassword/Pin`,
    /// `UserManager.RedeemPasswordResetPin`): every provider is offered it in
    /// turn, and the first that redeems it answers.
    ///
    /// The default fails, so impls without a reset store compile unchanged;
    /// the concrete manager overrides it.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NotFound`] when no provider redeems the PIN (upstream's
    /// built-in provider throws `ResourceNotFoundException`), or whatever a
    /// provider surfaces (a password that cannot be saved).
    async fn redeem_password_reset_pin(&self, pin: &str) -> Result<PinRedeemResult, ServiceError> {
        let _ = pin;
        Err(ServiceError::backend(
            "redeem_password_reset_pin is not wired on this UserManager",
        ))
    }

    /// Projects a user row into the full public [`UserDto`].
    ///
    /// Port of `UserManager.GetUserDto`: assembles the user's
    /// [`UserConfiguration`] and
    /// [`UserPolicy`] from the `Users` row plus
    /// its `Permissions`/`Preferences`/`AccessSchedules`. `server_id` is the
    /// hosting application's system id. Upstream's optional `remoteEndPoint`
    /// argument is unused there, so it has no counterpart here.
    async fn get_user_dto(
        &self,
        user: &UserEntity,
        server_id: Option<String>,
    ) -> Result<UserDto, ServiceError>;

    /// The libraries `user` hides from Latest
    /// (`UserConfiguration.LatestItemsExcludes`), as [`Self::get_user_dto`]
    /// reports them.
    ///
    /// `/Items/Latest` and `/UserItems/Resume` need only this list. The default
    /// body builds the whole DTO; a manager that caches the DTO answers from
    /// the cache without copying it.
    async fn latest_items_excludes(&self, user: &UserEntity) -> Result<Vec<Uuid>, ServiceError> {
        Ok(self
            .get_user_dto(user, None)
            .await?
            .configuration
            .map_or_default(|c| c.latest_items_excludes))
    }

    /// The cache tag of `user`'s profile image (C#
    /// `ImageProcessor.GetImageCacheTag(User)`), `None` when they have none:
    /// the `PrimaryImageTag` [`Self::get_user_dto`] reports.
    ///
    /// Every request on a session stamps it as the session's
    /// `UserPrimaryImageTag`. The default body builds the whole DTO; a manager
    /// that caches the DTO answers from the cache without copying it.
    async fn user_primary_image_tag(
        &self,
        user: &UserEntity,
    ) -> Result<Option<String>, ServiceError> {
        Ok(self.get_user_dto(user, None).await?.primary_image_tag)
    }

    /// Updates a user's configuration (stopgap; prefer [`Self::update_user`]).
    async fn update_configuration(
        &self,
        user_id: Uuid,
        config: &UserConfiguration,
    ) -> Result<(), ServiceError>;

    /// Updates a user's policy (stopgap; prefer [`Self::update_user`]). The
    /// concrete manager announces every save, as upstream's
    /// `UpdatePolicyAsync` does, like [`Self::rename_user`].
    async fn update_policy(&self, user_id: Uuid, policy: &UserPolicy) -> Result<(), ServiceError>;

    /// Saves a policy as `POST /Users/{userId}/Policy` does: the save
    /// [`Self::update_policy`] makes, behind `UserController.UpdateUserPolicy`'s
    /// guards ([`policy_update_refusal`]).
    ///
    /// The default checks the guards over this trait's own reads before it
    /// saves, so impls without a store of their own compile unchanged. The
    /// concrete manager overrides it to read them inside the transaction that
    /// writes, so two concurrent saves cannot both pass a guard and leave the
    /// server without an administrator or an enabled user.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NotFound`] for an unknown user,
    /// [`ServiceError::Forbidden`] with the guard's message when a guard
    /// refuses, or whatever the save surfaces. The concrete manager announces
    /// a save that passes, as [`Self::update_policy`] does.
    async fn update_policy_guarded(
        &self,
        user_id: Uuid,
        policy: &UserPolicy,
    ) -> Result<PolicySaved, ServiceError> {
        let user = self
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {user_id}")))?;
        let current = self
            .get_user_dto(&user, None)
            .await?
            .policy
            .unwrap_or_default();
        let mut state = PolicyGuardState {
            was_administrator: current.is_administrator,
            was_disabled: current.is_disabled,
            administrators: 0,
            enabled_users: 0,
        };
        for other in self.get_users().await? {
            let other = self
                .get_user_dto(&other, None)
                .await?
                .policy
                .unwrap_or_default();
            state.administrators += i64::from(other.is_administrator);
            state.enabled_users += i64::from(!other.is_disabled);
        }
        if let Some(refusal) = policy_update_refusal(state, policy) {
            return Err(ServiceError::Forbidden(refusal.to_owned()));
        }
        self.update_policy(user_id, policy).await?;
        Ok(PolicySaved {
            newly_disabled: policy.is_disabled && !state.was_disabled,
        })
    }

    /// Sets the administrator flag an external sign-in reported for a user:
    /// an authentication provider's
    /// [`ProviderAuthenticationResult::administrator`](crate::security::ProviderAuthenticationResult::administrator),
    /// or a directory or identity-provider role on a sign-in path that does
    /// not go through [`Self::authenticate_user`].
    ///
    /// The last administrator is never demoted, an owner decision
    /// (2026-11-01): the user stays one and the sign-in goes on
    /// ([`AdminFlagOutcome::KeptLastAdministrator`], which the concrete
    /// manager logs as a warning). Unlike [`policy_update_refusal`], this
    /// never refuses. The caller may hold the user's login lock, so an
    /// implementation must not take it.
    ///
    /// The default reads the flags through this trait and saves with
    /// [`Self::update_policy`], so impls without a store of their own compile
    /// unchanged. An implementation whose `update_policy` takes the user's
    /// login lock must override it, or the password path waits on that lock
    /// forever. The concrete manager overrides it to count the
    /// administrators inside the transaction that writes the flag, so two
    /// administrators demoted by concurrent sign-ins cannot both pass the
    /// check, and to take no lock.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NotFound`] for an unknown user, or whatever the save
    /// surfaces. The concrete manager announces nothing, as upstream's LDAP
    /// plugin saves the flag with `UpdateUserAsync`; this default saves
    /// through [`Self::update_policy`], which an implementation may announce.
    async fn apply_external_administrator(
        &self,
        user_id: Uuid,
        administrator: bool,
    ) -> Result<AdminFlagOutcome, ServiceError> {
        let user = self
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user {user_id}")))?;
        let mut policy = self
            .get_user_dto(&user, None)
            .await?
            .policy
            .unwrap_or_default();
        if policy.is_administrator == administrator {
            return Ok(AdminFlagOutcome::Unchanged);
        }
        if !administrator {
            let mut administrators = 0_usize;
            for other in self.get_users().await? {
                let other = self.get_user_dto(&other, None).await?.policy;
                administrators += usize::from(other.is_some_and(|p| p.is_administrator));
            }
            if administrators <= 1 {
                return Ok(AdminFlagOutcome::KeptLastAdministrator);
            }
        }
        policy.is_administrator = administrator;
        self.update_policy(user_id, &policy).await?;
        Ok(AdminFlagOutcome::Applied)
    }

    /// Clears a user's profile image: deletes the stored file (a missing file is
    /// not an error) and the `ImageInfos` row, as `DELETE /UserImage` does.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] when the file cannot be deleted for lack of
    /// permission (C# `UnauthorizedAccessException`); the row is then kept.
    async fn clear_profile_image(&self, user: &UserEntity) -> Result<(), ServiceError>;

    /// Stores caller-supplied profile-image bytes for a user.
    ///
    /// Port of the `POST /UserImage` tail: replace any existing profile-image row
    /// (like upstream, a previous file at a different path is left on disk), write
    /// the decoded bytes to `{UserConfigurationDirectoryPath}/{Username}/profile{extension}`,
    /// and persist the user (`_providerManager.SaveImage(stream, mime, path)` +
    /// `UpdateUserAsync`). `extension` is the image extension derived from the
    /// upload `Content-Type` (e.g. `.png`).
    ///
    /// The default implementation returns an error, so impls without a
    /// profile-image store compile unchanged; the concrete manager overrides it.
    ///
    /// # Errors
    ///
    /// [`ServiceError::InvalidInput`] when the username would escape the user
    /// configuration directory (C# `PathHelper.IsContainedIn` → `400 Invalid
    /// user.`), [`ServiceError::Backend`] from the default implementation, or
    /// whatever error the concrete write surfaces.
    async fn save_profile_image(
        &self,
        user: &UserEntity,
        content: &[u8],
        mime_type: &str,
        extension: &str,
    ) -> Result<(), ServiceError> {
        let _ = (user, content, mime_type, extension);
        Err(ServiceError::backend(
            "save_profile_image is not wired on this UserManager",
        ))
    }

    /// Gets a user's profile image (`ImageInfos` row), or `None` when the user
    /// has no profile image set.
    ///
    /// Port of the `User.ProfileImage` accessor the image controller reads before
    /// serving `GET /UserImage`. The returned [`ItemImageInfo`] carries the
    /// stored path, last-modified time, and a [`ImageType::Profile`] type; width,
    /// height, and blurhash are unknown for user images and left at their
    /// defaults.
    ///
    /// [`ImageType::Profile`]: ferrofin_model::entities::ImageType::Profile
    ///
    /// The default is the no-image fallback ([`None`]), so impls without a
    /// profile-image store compile unchanged; the concrete manager overrides it.
    async fn get_profile_image(
        &self,
        user_id: Uuid,
    ) -> Result<Option<ItemImageInfo>, ServiceError> {
        let _ = user_id;
        Ok(None)
    }
}

fn _assert_object_safe_user_manager(_: &dyn UserManager) {}

/// Observes a committed user-data write with its pinned save reason.
/// The NFO consumer subscribes weakly so it may retain the user-data manager.
#[async_trait]
pub trait UserDataSaveListener: Send + Sync {
    /// Handles a successfully persisted write. Listener failures must not undo it.
    ///
    /// The user-data manager polls this once inline, as the event fires, and
    /// runs whatever is left in a detached task, which can outlast the request:
    /// decide on any live setting before the first await that can pend.
    async fn user_data_saved(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reason: ferrofin_model::entities::UserDataSaveReason,
    ) -> Result<(), ServiceError>;

    /// Whether the listener is also told of what a player's progress reports
    /// save, every few seconds: the item's own state and, for as long as a
    /// watched video plays again, the watched mark of its other versions.
    fn hears_progress(&self) -> bool {
        true
    }
}

/// The audio and subtitle tracks a playback progress report names, with the
/// user's "Remember audio selections" / "Remember subtitle selections"
/// settings, which decide what is kept of them (C#
/// `SessionManager.UpdatePlaybackSettings`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportedStreams {
    /// `PlaybackProgressInfo.AudioStreamIndex`.
    pub audio_stream_index: Option<i32>,
    /// `PlaybackProgressInfo.SubtitleStreamIndex`.
    pub subtitle_stream_index: Option<i32>,
    /// `User.RememberAudioSelections`.
    pub remember_audio: bool,
    /// `User.RememberSubtitleSelections`.
    pub remember_subtitles: bool,
}

impl ReportedStreams {
    /// Whether the report names a track of a kind the user does not want
    /// remembered, which resets both of the user's remembered tracks for the
    /// item (`OnPlaybackProgress`'s `ResetPlaybackStreamSelections` call,
    /// v12.2 `SessionManager.cs:1009-1013`).
    ///
    /// Deliberately as upstream: with one setting on and the other off, the
    /// reset also drops the index of the remembered kind that the same report
    /// just saved. Keeping it would diverge from v12.2, which is the owner's
    /// call (gl-116), not a fix to make here.
    #[must_use]
    pub fn resets_selections(&self) -> bool {
        (!self.remember_audio && self.audio_stream_index.is_some())
            || (!self.remember_subtitles && self.subtitle_stream_index.is_some())
    }

    /// Applies the report to the remembered `(audio, subtitle)` indices,
    /// returning whether either changed — `UpdatePlaybackSettings` (v12.2
    /// `SessionManager.cs:1016-1055`): with a setting on, a reported index
    /// replaces the remembered one and a report without one keeps it; with a
    /// setting off, the remembered index is cleared.
    pub fn apply_to(&self, audio: &mut Option<i32>, subtitle: &mut Option<i32>) -> bool {
        fn apply(remember: bool, reported: Option<i32>, kept: &mut Option<i32>) -> bool {
            let next = if remember { reported.or(*kept) } else { None };
            let changed = next != *kept;
            *kept = next;
            changed
        }
        let audio_changed = apply(self.remember_audio, self.audio_stream_index, audio);
        let subtitle_changed = apply(
            self.remember_subtitles,
            self.subtitle_stream_index,
            subtitle,
        );
        audio_changed || subtitle_changed
    }
}

/// Reads and writes per-user, per-item playback/rating data.
///
/// Port of `IUserDataManager`. User/item arguments become [`Uuid`] identities;
/// results are the [`UserItemDataDto`] presentation DTO. The committed-write
/// listener carries the source `UserDataSaved` reason to its NFO consumer.
#[async_trait]
pub trait UserDataManager: Send + Sync {
    /// Saves user data supplied as an update DTO.
    async fn save_user_data(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        user_data: &UpdateUserItemDataDto,
    ) -> Result<(), ServiceError>;

    /// Saves user data with the caller's source event reason. `clear_likes`
    /// takes the stored like or dislike away, which `user_data` cannot say: a
    /// field it does not set is left alone.
    /// The default preserves compatibility with implementations without listeners.
    async fn save_user_data_with_reason(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        user_data: &UpdateUserItemDataDto,
        clear_likes: bool,
        reason: ferrofin_model::entities::UserDataSaveReason,
    ) -> Result<(), ServiceError> {
        let _ = (clear_likes, reason);
        self.save_user_data(user_id, item_id, user_data).await
    }

    /// Gets the remembered audio and subtitle stream indices for an item.
    ///
    /// Port of the `UserDataManager.GetUserData(user, item)` call inside
    /// `SetDefaultAudioAndSubtitleStreamIndices`: only the stream-index fields
    /// are needed, so this avoids constructing the full DTO.  Returns
    /// `(audio_stream_index, subtitle_stream_index)`, both `None` when no
    /// user-data row exists.
    async fn get_stream_default_data(
        &self,
        item_id: Uuid,
        user_id: Uuid,
    ) -> Result<(Option<i32>, Option<i32>), ServiceError> {
        let _ = (item_id, user_id);
        Ok((None, None))
    }

    /// Batch form of [`Self::get_stream_default_data`] for one user across
    /// many items, keyed by item id; an item that remembers neither index
    /// (or has no user-data row) is absent.
    ///
    /// Lets the item DTO's `MediaSources` select each page item's default
    /// streams (`GetStaticMediaSources(item, true, user)`, v12.2
    /// `DtoService.cs:410`) in one read instead of one per item. The default
    /// loops the single-item form; the concrete manager overrides it.
    async fn get_stream_default_data_batch(
        &self,
        item_ids: &[Uuid],
        user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, (Option<i32>, Option<i32>)>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &item_id in item_ids {
            let remembered = self.get_stream_default_data(item_id, user_id).await?;
            if remembered != (None, None) {
                map.insert(item_id, remembered);
            }
        }
        Ok(map)
    }

    /// Gets the presentation DTO of a user's data for an item, or `None`.
    async fn get_user_data_dto(
        &self,
        item_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<UserItemDataDto>, ServiceError>;

    /// Batch form of [`Self::get_user_data_dto`] for one user across many
    /// items, keyed by item id.
    ///
    /// The default loops the per-item call so impls compile unchanged; the
    /// concrete manager overrides it with a single query — the per-item form
    /// is an N+1 that dominates list-endpoint latency under concurrent load.
    async fn get_user_data_dtos(
        &self,
        item_ids: &[Uuid],
        user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &item_id in item_ids {
            if let Some(dto) = self.get_user_data_dto(item_id, user_id).await? {
                map.insert(item_id, dto);
            }
        }
        Ok(map)
    }

    /// Row-aware form of [`Self::get_user_data_dtos`].
    ///
    /// When an item has **no** stored `UserData` row, C#
    /// `UserDataManager.GetUserData(User, BaseItem)` synthesizes one keyed by
    /// `item.GetUserDataKeys()[0]` — `"Year-2020"` for a year, `"Studio-Acme"`
    /// for a studio, `"<series guid>001001"` for an episode. Deriving that needs
    /// the item's *metadata*, not just its id, so the id-only batch above has to
    /// read every unwritten item's identity again to answer with it.
    ///
    /// The DTO service already holds the rows it is projecting, so passing them
    /// through saves that read and keeps the derivation off the N+1 path. The
    /// default delegates to the id-only form, leaving fakes and any impl that
    /// has not overridden it exactly as they were.
    ///
    /// `include_provider_ids` mirrors upstream's **navigation hydration**: the
    /// key of a movie/series/album is a provider id when the query that loaded
    /// the row ran `.Include(e => e.Provider)`, which
    /// `BaseItemRepository.ApplyNavigations` does only for
    /// `ItemFields.ProviderIds` (v12.4 `BaseItemRepository.QueryBuilding.cs:257-260`)
    /// while `RetrieveItem` always does (`BaseItemRepository.Querying.cs:569`).
    /// Pass `false` and the derivation behaves as it does on a plain
    /// list query, which is what Jellyfin answers there.
    async fn get_user_data_dtos_for_rows(
        &self,
        items: &[BaseItemEntity],
        user_id: Uuid,
        include_provider_ids: bool,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        let _ = include_provider_ids;
        let ids: Vec<Uuid> = items
            .iter()
            .filter_map(|i| Uuid::parse_str(&i.id).ok())
            .collect();
        self.get_user_data_dtos(&ids, user_id).await
    }

    /// [`Self::get_user_data_dtos_for_rows`] with the provider ids hydrated
    /// (`include_provider_ids: true`) from `providers`, the `BaseItemProviders`
    /// rows the caller has already read for the page: each item's
    /// `(ProviderId, ProviderValue)` pairs in the order the table returned
    /// them. The DTO service reads them for `ProviderIds`/`ExternalUrls`
    /// anyway, so the page reads the table once.
    ///
    /// The map may hold items whose kind keys no user data by provider; they
    /// are ignored as the derivation ignores them. It may also hold ids that
    /// are not in `items` (the page's series, read in the same query for their
    /// links); only the ids of `items` are looked up. The default reads the rows
    /// again through the hydrating form, so fakes and impls that have not
    /// overridden it answer as before.
    async fn get_user_data_dtos_for_rows_with_providers(
        &self,
        items: &[BaseItemEntity],
        user_id: Uuid,
        providers: &std::collections::HashMap<Uuid, Vec<(String, String)>>,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        let _ = providers;
        self.get_user_data_dtos_for_rows(items, user_id, true).await
    }

    /// Sets — or clears, when `likes` is `None` — a user's like flag for an item,
    /// returning the item's user data as [`Self::get_user_data_dto`] reads it
    /// (C# `GetUserDataDto`: played numbers and version resume filled in).
    ///
    /// Unlike [`Self::save_user_data`]'s merge semantics (an absent field is left
    /// unchanged), a `None` here **explicitly clears** the stored like, matching
    /// C# `UpdateUserItemRatingInternal` with `Likes = null`. The default
    /// implementation only persists the set case (via [`Self::save_user_data`]);
    /// the concrete manager overrides it to also persist a clear.
    async fn set_likes(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        likes: Option<bool>,
    ) -> Result<UserItemDataDto, ServiceError> {
        if let Some(v) = likes {
            let update = UpdateUserItemDataDto {
                likes: Some(v),
                ..UpdateUserItemDataDto::default()
            };
            self.save_user_data(user_id, item_id, &update).await?;
        }
        self.get_user_data_dto(item_id, user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found(format!("user data for item {item_id}")))
    }

    /// Gets user-data DTOs for several items in one batch.
    async fn get_user_data_batch(
        &self,
        item_ids: &[Uuid],
        user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError>;

    /// [`Self::get_user_data_batch`] for a caller that reads only what the
    /// user played: the item's play state, position and last-played date.
    /// Each item the user stored a row for is answered as there.
    ///
    /// An item the user never wrote may be absent. The empty row
    /// [`Self::get_user_data_batch`] answers for it is keyed by the item's
    /// first user-data key, which has to be derived from the item's metadata,
    /// yet it is never played and holds no position, so such a caller answers
    /// alike without it. The concrete manager leaves those items out and
    /// derives keys only for the items with a stored row, to choose between
    /// their rows. The default answers with [`Self::get_user_data_batch`],
    /// so fakes and other impls compile unchanged.
    async fn get_stored_user_data_batch(
        &self,
        item_ids: &[Uuid],
        user_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
        self.get_user_data_batch(item_ids, user_id).await
    }

    /// Updates play state from a reported position, returning whether the item
    /// is now considered played to completion.
    async fn update_play_state(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reported_position_ticks: Option<i64>,
    ) -> Result<bool, ServiceError>;

    /// Updates play state with PlaybackProgress or PlaybackFinished preserved.
    async fn update_play_state_with_reason(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reported_position_ticks: Option<i64>,
        reason: ferrofin_model::entities::UserDataSaveReason,
    ) -> Result<bool, ServiceError> {
        let _ = reason;
        self.update_play_state(user_id, item_id, reported_position_ticks)
            .await
    }

    /// Records a playback progress report for one user, returning whether the
    /// item is now played to completion — C# `SessionManager.OnPlaybackProgress
    /// (user, item, info)`: the reported position as [`Self::update_play_state`]
    /// takes it, the reported tracks as `UpdatePlaybackSettings` keeps them
    /// ([`ReportedStreams`]), one save for both (also when the report carries no
    /// position but changes a track), then
    /// [`Self::reset_playback_stream_selections`] when
    /// [`ReportedStreams::resets_selections`] holds.
    ///
    /// The default saves only the position before the reset, so fakes compile
    /// unchanged; the concrete manager keeps the tracks too.
    async fn update_play_progress(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        reported_position_ticks: Option<i64>,
        streams: ReportedStreams,
    ) -> Result<bool, ServiceError> {
        let played = self
            .update_play_state(user_id, item_id, reported_position_ticks)
            .await?;
        if streams.resets_selections() {
            self.reset_playback_stream_selections(user_id, item_id)
                .await?;
        }
        Ok(played)
    }

    /// Records that playback of an item just started for a user.
    ///
    /// Port of the user-data half of C# `SessionManager.OnPlaybackStart`:
    /// increments `PlayCount`, stamps `LastPlayedDate` (the column Next Up's
    /// recently-watched filter reads — without this stamp a normally-watched
    /// series never surfaces there), and marks non-resumable kinds played
    /// outright.
    /// The default is a no-op so test fakes compile unchanged; the concrete
    /// manager implements the real write.
    async fn record_playback_start(
        &self,
        user_id: Uuid,
        item_id: Uuid,
    ) -> Result<(), ServiceError> {
        let _ = (user_id, item_id);
        Ok(())
    }

    /// Marks an item as played for a user, returning its user data as
    /// [`Self::get_user_data_dto`] reads it once the mark is saved.
    ///
    /// Port of `BaseItem.MarkPlayed`: sets `Played`, resets the resume position,
    /// stamps `LastPlayedDate` (defaulting to now), and — when `date_played` is
    /// supplied — increments `PlayCount` (always at least one). A container (a
    /// series, season, album, box set, playlist or folder) is not marked
    /// itself: the `Folder`/`BoxSet` overrides mark the items under it. The DTO
    /// is the container's user data, with its played state rolled up from
    /// those items where the kind takes it from its children.
    async fn mark_played(
        &self,
        user_id: Uuid,
        item_id: Uuid,
        date_played: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<UserItemDataDto, ServiceError>;

    /// Marks an item as unplayed for a user, returning its user data as
    /// [`Self::get_user_data_dto`] reads it once the mark is saved.
    ///
    /// Port of `BaseItem.MarkUnplayed` / `ResetPlayedState`: clears `Played`,
    /// the play count, the resume position, and `LastPlayedDate`. A container
    /// resets the items under it instead, as [`Self::mark_played`] describes,
    /// and drops any play state left on its own row.
    async fn mark_unplayed(
        &self,
        user_id: Uuid,
        item_id: Uuid,
    ) -> Result<UserItemDataDto, ServiceError>;

    /// Clears remembered audio/subtitle stream selections for a user/item pair.
    async fn reset_playback_stream_selections(
        &self,
        user_id: Uuid,
        item_id: Uuid,
    ) -> Result<(), ServiceError>;

    /// The slice of the user's policy that `CanDelete(user)`, `GetPlayAccess(user)`
    /// and `CanDownload(user)` read (C# `BaseItem.IsAuthorizedToDelete`, its
    /// `BoxSet`/`Playlist` overrides, and `IsAuthorizedToDownload`), for the
    /// DTO builder's per-user `CanDelete`/`CanDownload`/`PlayAccess` and the delete
    /// endpoints' check, which use the same value.
    ///
    /// `None` means "no policy known". `CanDownload` then falls back to the
    /// file-level fact, while `CanDelete` is `false` and `PlayAccess` is `None`:
    /// neither permission is granted on an unknown policy. The default returns `None`; the
    /// concrete manager reads the `Permissions` and `Preferences` rows.
    async fn get_content_permissions(
        &self,
        user_id: Uuid,
    ) -> Result<Option<ContentPermissions>, ServiceError> {
        let _ = user_id;
        Ok(None)
    }

    /// The user's three PLAYBACK permissions.
    ///
    /// Backs `MediaSourceManager.GetStaticMediaSources` /
    /// `GetPlaybackMediaSources`' per-user overwrite (v10.11.8
    /// Emby.Server.Implementations/Library/MediaSourceManager.cs:355-372 and
    /// :204-217), which re-sets `SupportsTranscoding` — and, for video,
    /// `SupportsDirectStream` — from the user's policy AFTER the source has
    /// been built.
    ///
    /// It sits beside [`Self::get_content_permissions`] for the same reason
    /// that one does: both are a small bundle of `Permissions` rows read on one
    /// request for one caller, and both belong with the per-user data rather
    /// than in the manager that consumes them.
    ///
    /// `None` means "no policy known", and the caller must then leave the
    /// source untouched — upstream's `if (user is not null)` path. It is
    /// deliberately not three `false`s, which would tell a client the item can
    /// be neither remuxed nor transcoded. The default returns it; the concrete
    /// manager reads the `Permissions` rows.
    async fn get_playback_permissions(
        &self,
        user_id: Uuid,
    ) -> Result<Option<PlaybackPermissions>, ServiceError> {
        let _ = user_id;
        Ok(None)
    }
}

fn _assert_object_safe_user_data_manager(_: &dyn UserDataManager) {}

/// Builds the per-user "views" (home rows / latest sections).
///
/// Port of `IUserViewManager`. The domain `Folder`/`UserView` returns become
/// [`BaseItemEntity`] rows; the C# query params become plain arguments.
#[async_trait]
pub trait UserViewManager: Send + Sync {
    /// Gets the top-level views for a user.
    async fn get_user_views(&self, user_id: Uuid) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Gets the top-level views `query` asks for: port of
    /// `UserViewManager.GetUserViews(UserViewQuery)`. `include_hidden` keeps
    /// the views the user hid from their home screen (profile settings use it
    /// so hidden views can be re-enabled), `include_external_content` the
    /// Live TV view, and `preset_views` lists a library of a named type as its
    /// shadow view. Managers that implement none of them can use the ordinary
    /// view list for every request.
    async fn get_user_views_with_query(
        &self,
        user_id: Uuid,
        query: &crate::options::UserViewQuery,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let _ = query;
        self.get_user_views(user_id).await
    }

    /// Gets the server's media folders — the user-root children — for an
    /// administrator. It reads no user, so it lists libraries a user may not
    /// open: on a user's behalf, read
    /// [`get_user_root_children`](Self::get_user_root_children) instead.
    ///
    /// Port of `LibraryController.GetMediaFolders`, which returns
    /// `GetUserRootFolder().Children` and the playlists folder sorted by
    /// `SortName` in the request culture, less the libraries whose options
    /// disable them. Unlike
    /// [`get_user_views`](Self::get_user_views) (the library collection folders
    /// only), this also includes the playlists folder
    /// ([`BaseItemKind`]`::PlaylistsFolder`, `ManualPlaylistsFolder` to
    /// clients), which startup provisions once, as Jellyfin's
    /// `CreateRootFolder` does; a read never writes it.
    async fn get_media_folders(&self) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Gets the user-root children `user` may open.
    ///
    /// Port of `GetUserRootFolder().GetChildren(user, true)`: the rows of
    /// [`get_media_folders`](Self::get_media_folders) that pass `IsVisible`,
    /// with the libraries first and the playlists folder after them, where
    /// `get_media_folders` sorts it among them. Unlike
    /// [`get_user_views`](Self::get_user_views), the user's home-screen choice
    /// (`MyMediaExcludes`) does not narrow it.
    ///
    /// # Errors
    /// Returns a backend error when the implementation has no visibility
    /// evaluator: every library is never the fallback for an access check.
    async fn get_user_root_children(
        &self,
        user: &UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Gets the user's latest media, grouped by index container.
    ///
    /// Port of `UserViewManager.GetLatestItems`: ONE query across every parent
    /// (the root folders the user may open minus `latest_item_excludes`, or
    /// the `parent_id` folder), ordered `DateCreated DESC, SortName DESC, ProductionYear DESC`
    /// and over-fetched to `limit * 5` rows. A grouped request whose first
    /// typed parent is tvshows, music or movies takes that type's own query
    /// instead, and one with no typed parent the `unknown` merge of the movies
    /// and tvshows ones ([`ItemRepository::get_latest_item_list`] — one
    /// Episode, Season or Series card per newest series for tvshows, the newest
    /// albums for music, the newest row of each presentation key for movies).
    /// The rows are then bucketed by their `LatestItemsIndexContainer` (episode
    /// → series, track → music album, photo → photo album; folders and every
    /// other kind — a `MusicAlbum` included — stand alone) in first-seen order,
    /// stopping once `limit` groups exist.
    ///
    /// Each tuple is the C# `Tuple<BaseItem, List<BaseItem>>`: the container
    /// (`None` for an ungrouped row) and the rows that fell under it. Virtual
    /// items are always excluded, matching upstream.
    ///
    /// [`ItemRepository::get_latest_item_list`]: crate::persistence::ItemRepository::get_latest_item_list
    async fn get_latest_items(
        &self,
        query: &crate::options::LatestItemsQuery,
        options: &DtoOptions,
    ) -> Result<Vec<(Option<BaseItemEntity>, Vec<BaseItemEntity>)>, ServiceError>;

    /// The id of the Live TV `UserView` row every Live TV channel item is
    /// parented to, provisioning the view if it does not exist yet.
    ///
    /// Port of `LiveTvManager.GetInternalLiveTvFolder()` (v10.11.8
    /// src/Jellyfin.LiveTv/LiveTvManager.cs:1258-1262), which is
    /// `GetNamedView(name, CollectionType.livetv, name)` — and `GetNamedView`
    /// (LibraryManager.cs:2856-2898) CREATES the folder and its row on first
    /// read. `GuideManager.GetChannel` passes the result as every channel
    /// item's `ParentId`, so the guide refresh needs it before it can store a
    /// channel as an item.
    ///
    /// Unlike [`get_user_views`](Self::get_user_views) this has NO per-user
    /// Live TV gate: upstream's `GetInternalLiveTvFolder` takes no user, and
    /// the channel rows exist regardless of who may see them (visibility is
    /// decided by the query scope, not by whether the row was written).
    ///
    /// The default returns `None` — a service with no item store behind it
    /// cannot provision anything, and a caller must treat that as "no parent
    /// known", never as an error.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn get_internal_live_tv_folder_id(&self) -> Result<Option<Uuid>, ServiceError> {
        Ok(None)
    }
}

fn _assert_object_safe_user_view_manager(_: &dyn UserViewManager) {}

/// Resolves and opens playable media sources for an item.
///
/// Port of `IMediaSourceManager` (the API-facing subset). Streams and sources
/// surface as `ferrofin-model` DTOs at this layer; the `AddParts`/live-stream
/// direct-provider internals are dropped for v1.
#[async_trait]
pub trait MediaSourceManager: Send + Sync {
    /// Gets the media streams of an item as presentation DTOs.
    async fn get_media_streams(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaStream>, ServiceError>;

    /// Batch form of [`Self::get_media_streams`] for a whole page, keyed by item.
    ///
    /// Lets a list DTO projection load every item's streams in one query instead
    /// of an N+1 (the 2-connection SQLite pool makes query count the cost). The
    /// default loops the single-item form; the concrete manager overrides it.
    async fn get_media_streams_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<Uuid, Vec<ferrofin_model::entities_media::MediaStream>>,
        ServiceError,
    > {
        let mut map = std::collections::HashMap::with_capacity(item_ids.len());
        for &id in item_ids {
            map.insert(id, self.get_media_streams(id).await?);
        }
        Ok(map)
    }

    /// The subset of `item_ids` that carry at least one LYRIC stream.
    ///
    /// Backs the DTO builder's `HasLyrics` (C# emits it on every `Audio` DTO,
    /// outside the `ItemFields` system — v10.11.8 DtoService.cs:308-311,
    /// `:421` on upstream master). The default
    /// derives it from [`Self::get_media_streams_batch`]; the concrete manager
    /// overrides it with a cheap ids-only query — same shape, and same reason
    /// for the override, as [`Self::get_item_ids_with_subtitles`].
    async fn get_item_ids_with_lyrics(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        let map = self.get_media_streams_batch(item_ids).await?;
        Ok(map
            .into_iter()
            .filter(|(_, streams)| {
                streams
                    .iter()
                    .any(|s| s.stream_type == ferrofin_model::entities::MediaStreamType::Lyric)
            })
            .map(|(id, _)| id)
            .collect())
    }

    /// The subset of `item_ids` that carry at least one subtitle stream.
    ///
    /// Backs the DTO builder's `HasSubtitles` (C# emits it on every video DTO,
    /// outside the `ItemFields` system, from the stored flag). The default
    /// derives it from [`Self::get_media_streams_batch`]; the concrete manager
    /// overrides it with a cheap ids-only `EXISTS` query so list pages don't
    /// materialize full stream rows.
    async fn get_item_ids_with_subtitles(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, ServiceError> {
        let map = self.get_media_streams_batch(item_ids).await?;
        Ok(map
            .into_iter()
            .filter(|(_, streams)| {
                streams
                    .iter()
                    .any(|s| s.stream_type == ferrofin_model::entities::MediaStreamType::Subtitle)
            })
            .map(|(id, _)| id)
            .collect())
    }

    /// The merged alternate-version rows for a page of primary item ids, keyed
    /// by primary id; primaries with no alternates are absent.
    ///
    /// Lets a DTO projection include every merged item's extra selectable
    /// sources (C# `GetStaticMediaSources` includes `LinkedAlternateVersions`)
    /// without a per-item query. The default reports no alternates — correct
    /// wherever version groups don't exist; the concrete manager overrides it
    /// with the repository's batched lookup.
    async fn get_alternate_versions_batch(
        &self,
        primary_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<Uuid, Vec<ferrofin_db::entities::base_items::BaseItemEntity>>,
        ServiceError,
    > {
        let _ = primary_ids;
        Ok(std::collections::HashMap::new())
    }

    /// [`Self::get_alternate_versions_batch`] with, beside each row, whether
    /// it has versions of its own (some other row names it as its
    /// `PrimaryVersionId`), read in the same query. The default flags every
    /// row the unflagged form returns.
    async fn get_alternate_versions_batch_flagged(
        &self,
        primary_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<
            Uuid,
            Vec<(ferrofin_db::entities::base_items::BaseItemEntity, bool)>,
        >,
        ServiceError,
    > {
        Ok(self
            .get_alternate_versions_batch(primary_ids)
            .await?
            .into_iter()
            .map(|(id, rows)| (id, rows.into_iter().map(|row| (row, true)).collect()))
            .collect())
    }

    /// Gets the media attachments of an item as presentation DTOs.
    async fn get_media_attachments(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ferrofin_model::entities_media::MediaAttachment>, ServiceError>;

    /// Batch form of [`Self::get_media_attachments`] for a whole page, keyed by
    /// item (items with none are absent). The default loops the single-item
    /// form; the concrete manager runs one query.
    async fn get_media_attachments_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<
        std::collections::HashMap<Uuid, Vec<ferrofin_model::entities_media::MediaAttachment>>,
        ServiceError,
    > {
        let mut map = std::collections::HashMap::new();
        for &id in item_ids {
            let attachments = self.get_media_attachments(id).await?;
            if !attachments.is_empty() {
                map.insert(id, attachments);
            }
        }
        Ok(map)
    }

    /// Gets the playback media sources for an item and user. A nil `user_id`
    /// is no user, upstream's `null` `User`: nothing per-user is applied.
    async fn get_playback_media_sources(
        &self,
        item_id: Uuid,
        user_id: Uuid,
        allow_media_probe: bool,
        enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError>;

    /// [`Self::get_playback_media_sources`] for an item and user the caller has already read, as
    /// upstream's `GetPlaybackMediaSources(BaseItem item, User user, …)` takes them: their rows
    /// are not read again. `user`, when given, is `user_id`'s row.
    async fn get_playback_media_sources_for(
        &self,
        item: &BaseItemEntity,
        user: Option<&UserEntity>,
        user_id: Uuid,
        allow_media_probe: bool,
        enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let _ = user;
        let id = Uuid::parse_str(&item.id)
            .map_err(|_| ServiceError::invalid_input("the item's id is not a GUID"))?;
        self.get_playback_media_sources(id, user_id, allow_media_probe, enable_path_substitution)
            .await
    }

    /// Gets the static (non-probed) media sources for an item.
    ///
    /// An item that cannot have any (one that is not a video, an audio item
    /// or a Live TV channel: a folder, a by-name item, a photo, a book) is
    /// [`ServiceError::InvalidInput`], as upstream's `GetStaticMediaSources`
    /// throws `ArgumentException` for an item that is not `IHasMediaSources`.
    async fn get_static_media_sources(
        &self,
        item_id: Uuid,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError>;

    /// [`Self::get_static_media_sources`] for an item the caller has already
    /// read, as upstream's `GetStaticMediaSources(BaseItem item, …)` takes
    /// it, so an implementation need not read its row again. The default
    /// reads the sources by the row's id.
    async fn get_static_media_sources_for(
        &self,
        item: &BaseItemEntity,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let id = Uuid::parse_str(&item.id)
            .map_err(|_| ServiceError::invalid_input("the item's id is not a GUID"))?;
        self.get_static_media_sources(id, enable_path_substitution, user_id)
            .await
    }

    /// Opens a live stream and returns its media source. The caller owes one
    /// [`Self::close_live_stream`], which [`HeldLiveStream`] makes when nobody
    /// takes the answer. A call dropped before it answers leaves nothing open.
    ///
    /// [`HeldLiveStream`]: crate::held_live_stream::HeldLiveStream
    async fn open_live_stream(
        &self,
        request: &LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError>;

    /// Gets an already-open live stream's media source by id.
    async fn get_live_stream(&self, id: &str) -> Result<MediaSourceInfo, ServiceError>;

    /// Resolves the media source a stream request reads, for direct play and
    /// transcoding alike.
    ///
    /// Port of the selection in `StreamingHelpers.GetStreamingState`: an open
    /// live stream (`live_stream_id`) wins outright, since its source is the
    /// buffered copy of the tuner and the static sources would dial it again.
    /// Otherwise the source of the transcode job the request's `PlaySessionId`
    /// names (`job_source`, upstream's `GetTranscodingJob(PlaySessionId)
    /// .MediaSource`), whatever `media_source_id` says. Otherwise the item's
    /// playback sources for no user and unsubstituted, as the server reads the
    /// file itself (`GetPlaybackMediaSources(item, null, false, false)`:
    /// symlinks resolved, placeholders dropped, the queried version first, then
    /// widest first), taking the one `media_source_id` names, the first when
    /// none is named, and the first when the named id is the item's own. An id
    /// naming no source is `NotFound`, a deliberate divergence: upstream fails
    /// the request by accident, `400` for an unknown GUID (a null-source
    /// `ArgumentNullException`) and `500` for a non-GUID (`Guid.Parse`).
    async fn get_stream_media_source(
        &self,
        item_id: Uuid,
        media_source_id: Option<&str>,
        live_stream_id: Option<&str>,
        job_source: Option<&MediaSourceInfo>,
    ) -> Result<MediaSourceInfo, ServiceError> {
        if let Some(live_stream_id) = live_stream_id.map(str::trim).filter(|id| !id.is_empty()) {
            return self.get_live_stream(live_stream_id).await;
        }
        if let Some(source) = job_source {
            return Ok(source.clone());
        }
        let sources = self
            .get_playback_media_sources(item_id, Uuid::nil(), false, false)
            .await?;
        let chosen = match media_source_id.filter(|id| !id.is_empty()) {
            Some(id) => match sources.iter().position(|s| s.id_matches(id)) {
                Some(i) => sources.into_iter().nth(i),
                None if Uuid::parse_str(id).is_ok_and(|g| g == item_id) => {
                    sources.into_iter().next()
                }
                None => None,
            },
            None => sources.into_iter().next(),
        };
        chosen.ok_or_else(|| ServiceError::NotFound(format!("no media source for item {item_id}")))
    }

    /// The media source a playback report names: the open live stream
    /// `live_stream_id` names when it is non-empty, else the source of `item`
    /// (a row the caller has read) whose id is `media_source_id`, or `None`
    /// when no source has that id.
    ///
    /// Port of `MediaSourceManager.GetMediaSource(item, mediaSourceId,
    /// liveStreamId, enablePathSubstitution)`. Unlike
    /// [`Self::get_stream_media_source`], an id that names no source is no
    /// source, never the first one. Upstream searches
    /// `GetPlaybackMediaSources(item, null, false, …)`. With no user and no
    /// probe, that is the static and channel sources, sorted. This searches
    /// the userless [`Self::get_static_media_sources_for`], which holds the same
    /// sources. Only the order differs, and a search by id does not depend on
    /// it. The id is compared with [`MediaSourceInfo::id_matches`], so a guid
    /// in any spelling matches, where upstream compares the strings ignoring
    /// case.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NotFound`] for a live stream that is not open, which
    /// upstream's `GetLiveStream` throws too, and a storage failure.
    async fn get_media_source(
        &self,
        item: &BaseItemEntity,
        media_source_id: &str,
        live_stream_id: Option<&str>,
        enable_path_substitution: bool,
    ) -> Result<Option<MediaSourceInfo>, ServiceError> {
        if let Some(live_stream_id) = live_stream_id.filter(|id| !id.is_empty()) {
            return self.get_live_stream(live_stream_id).await.map(Some);
        }
        Ok(self
            .get_static_media_sources_for(item, enable_path_substitution, None)
            .await?
            .into_iter()
            .find(|source| source.id_matches(media_source_id)))
    }

    /// Closes an open live stream.
    async fn close_live_stream(&self, id: &str) -> Result<(), ServiceError>;
}

fn _assert_object_safe_media_source_manager(_: &dyn MediaSourceManager) {}

/// Orchestrates search across registered providers.
///
/// Port of `ISearchManager`. The `AddParts`/`GetProviders` provider-registry
/// methods are dropped (registration is `ferrofin-core`'s job); results reuse
/// [`SearchHint`] and [`SearchResult`].
#[async_trait]
pub trait SearchManager: Send + Sync {
    /// Gets ranked search hints for autocomplete/typeahead.
    async fn get_search_hints(
        &self,
        query: &SearchQuery,
    ) -> Result<QueryResult<SearchHint>, ServiceError>;

    /// The candidates the search providers find for `query`, best score first.
    ///
    /// Port of `ISearchManager.GetSearchResultsAsync` (v12.4): the providers'
    /// results merged, each id with its best score, at most `query.limit`
    /// (100 when `None`) of them. A provider that fails contributes nothing.
    async fn get_search_results(
        &self,
        query: &SearchProviderQuery,
    ) -> Result<SearchResults, ServiceError>;
}

fn _assert_object_safe_search_manager(_: &dyn SearchManager) {}

/// Builds "instant mix" playlists from a seed.
///
/// Port of `IMusicManager`. The domain `BaseItem`/`MusicArtist` seeds become
/// [`Uuid`] identities; results are [`BaseItemEntity`] rows.
#[async_trait]
pub trait MusicManager: Send + Sync {
    /// Builds an instant mix seeded by an item.
    async fn get_instant_mix_from_item(
        &self,
        item_id: Uuid,
        user_id: Option<Uuid>,
        dto_options: &DtoOptions,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;

    /// Builds an instant mix seeded by genre names.
    async fn get_instant_mix_from_genres(
        &self,
        genres: &[String],
        user_id: Option<Uuid>,
        dto_options: &DtoOptions,
    ) -> Result<Vec<BaseItemEntity>, ServiceError>;
}

fn _assert_object_safe_music_manager(_: &dyn MusicManager) {}

/// Watches library filesystems for changes.
///
/// Port of `ILibraryMonitor`. The C# methods are synchronous file-watcher
/// hooks; they stay `async fn -> Result` here so implementations may do I/O and
/// surface failures uniformly.
#[async_trait]
pub trait LibraryMonitor: Send + Sync {
    /// Starts monitoring: watches the libraries' roots as they are now. A
    /// library-structure change asks for [`restart`](Self::restart) instead,
    /// which does not wait for the watches.
    async fn start(&self) -> Result<(), ServiceError>;

    /// Stops monitoring.
    async fn stop(&self) -> Result<(), ServiceError>;

    /// Asks for the watches to be rebuilt for the library structure as it is
    /// now, a [`stop`](Self::stop) and then a [`start`](Self::start): what
    /// every library-structure change ends with (`LibraryStructureController`,
    /// `LibraryManager.AddVirtualFolder`). Returns before any watch exists, as
    /// upstream's `Start` does (it creates each watcher on a thread-pool task):
    /// a recursive watch walks the library's whole tree, and the change that
    /// asked has already been made. Overlapping requests are served one
    /// restart at a time, each reading the structure when it runs, so the
    /// watches end up matching the latest one.
    fn restart(&self);

    /// Signals that `path` changed on disk, as the filesystem watcher saw it
    /// (a refresh it starts is labelled [`ScanTrigger::Watcher`]).
    async fn report_file_system_changed(&self, path: &str) -> Result<(), ServiceError>;

    /// Signals that `path` changed on disk, as an *arr webhook reported it
    /// (`POST /Library/{Series,Movies}/…`, `POST /Library/Media/Updated`):
    /// upstream's same `ReportFileSystemChanged` — the same debounce and the
    /// same refresh as the watcher's — except that a refresh it starts is
    /// labelled [`ScanTrigger::Webhook`] in logs and metrics. Defaults to
    /// [`report_file_system_changed`](Self::report_file_system_changed).
    async fn report_webhook_change(&self, path: &str) -> Result<(), ServiceError> {
        self.report_file_system_changed(path).await
    }
}

fn _assert_object_safe_library_monitor(_: &dyn LibraryMonitor) {}

/// What Live TV's recordings need of the library: the part of
/// `ILibraryManager` that `RecordingsManager` calls.
///
/// Ferrofin's own seam rather than the managers themselves, because a
/// structure change here also has to restart the library monitor and queue the
/// scan, which upstream's `AddVirtualFolder(.., refreshLibrary: true)` does
/// inside the library manager. The composition root implements it over
/// [`VirtualFolderManager`], [`LibraryManager`] and [`LibraryMonitor`].
#[async_trait]
pub trait RecordingLibrary: Send + Sync {
    /// `ILibraryManager.GetVirtualFolders`.
    async fn virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError>;

    /// `ILibraryManager.AddVirtualFolder(name, type, options, refreshLibrary: true)`.
    async fn add_virtual_folder(
        &self,
        name: &str,
        collection_type: Option<CollectionTypeOptions>,
        options: &LibraryOptions,
    ) -> Result<(), ServiceError>;

    /// `ILibraryManager.RemoveVirtualFolder(name, refreshLibrary: true)`.
    async fn remove_virtual_folder(&self, name: &str) -> Result<(), ServiceError>;

    /// `ILibraryManager.RemoveMediaPath(name, path)`.
    async fn remove_media_path(&self, name: &str, path: &str) -> Result<(), ServiceError>;

    /// `ILibraryManager.QueueLibraryScan`.
    async fn queue_library_scan(&self) -> Result<(), ServiceError>;

    /// `RecordingsManager.TriggerRefresh(path)`: queues the refresh of the item
    /// nearest `path`, which also drops the item of a file that has gone.
    async fn refresh_path(&self, path: &str) -> Result<(), ServiceError>;

    /// `ILibraryManager.FindByPath(path, isFolder)`: the id of the item at
    /// exactly `path` (stored as it is, or in its `%AppDataPath%` form), a
    /// folder or not as `is_folder` says, the newest `DateCreated` first.
    async fn find_by_path(&self, path: &str, is_folder: bool)
    -> Result<Option<Uuid>, ServiceError>;

    /// The files below the folder `folder_id`, with their paths, newest
    /// `DateCreated` first: what `RecordingsManager.EnforceKeepUpTo` asks of a
    /// series folder (`GetItemList` with `Recursive`, `IsFolder = false` and
    /// `IsVirtualItem = false`, then `IsFileProtocol`).
    async fn files_under(&self, folder_id: Uuid) -> Result<Vec<(Uuid, String)>, ServiceError>;

    /// `ILibraryManager.DeleteItem(item, new DeleteOptions { DeleteFileLocation
    /// = true }, true)`: the item goes, with its files.
    async fn delete_item(&self, id: Uuid) -> Result<(), ServiceError>;
}

fn _assert_object_safe_recording_library(_: &dyn RecordingLibrary) {}

/// The server's own file writes, which the library monitor must not take for
/// a change to rescan: `ILibraryMonitor.ReportFileSystemChangeBeginning` and
/// `ReportFileSystemChangeComplete` as upstream's writers call them around a
/// subtitle, lyric, NFO or image save, and around a collection's or a
/// playlist's folder. Synchronous, so a blocking write can bracket itself; a
/// [`SelfWrite`] span ends a write on every way out, as upstream's `finally`.
pub trait SelfWriteGuard: Send + Sync {
    /// The server starts writing `path`: a change to it, under it, or to the
    /// folder holding it is ignored until it completes.
    fn begin(&self, path: &str);

    /// The write to `path` is over. The change stays ignored a while longer,
    /// since filesystem events often arrive late; with `refresh_path` the path
    /// is then reported as changed.
    fn complete(&self, path: &str, refresh_path: bool);
}

fn _assert_object_safe_self_write_guard(_: &dyn SelfWriteGuard) {}

/// A [`SelfWriteGuard`] the composition root fills once the library monitor
/// exists. The writers are built before the monitor, so they hold this slot;
/// a write before it is filled is not bracketed, and the monitor watches
/// nothing yet then.
#[derive(Default)]
pub struct SelfWriteSlot {
    guard: std::sync::OnceLock<std::sync::Arc<dyn SelfWriteGuard>>,
}

impl std::fmt::Debug for SelfWriteSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelfWriteSlot")
            .field("filled", &self.guard.get().is_some())
            .finish_non_exhaustive()
    }
}

impl SelfWriteSlot {
    /// Fills the slot with the monitor's guard. The composition root fills
    /// it once; a second call is ignored (and asserted against in debug
    /// builds, as a wiring mistake).
    pub fn set(&self, guard: std::sync::Arc<dyn SelfWriteGuard>) {
        let first = self.guard.set(guard).is_ok();
        debug_assert!(first, "SelfWriteSlot filled twice");
    }
}

impl SelfWriteGuard for SelfWriteSlot {
    fn begin(&self, path: &str) {
        if let Some(guard) = self.guard.get() {
            guard.begin(path);
        }
    }

    fn complete(&self, path: &str, refresh_path: bool) {
        if let Some(guard) = self.guard.get() {
            guard.complete(path, refresh_path);
        }
    }
}

/// One server write under `path`: begun when created, completed (without a
/// refresh, as every upstream writer does) when dropped, so an early return
/// or an error still ends it. With no guard it does nothing.
#[must_use = "the write is complete as soon as this is dropped"]
pub struct SelfWrite {
    guard: Option<std::sync::Arc<dyn SelfWriteGuard>>,
    path: String,
}

impl std::fmt::Debug for SelfWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelfWrite")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl SelfWrite {
    /// Begins the write of `path` on `guard`, when there is one.
    pub fn begin(
        guard: Option<&std::sync::Arc<dyn SelfWriteGuard>>,
        path: impl Into<String>,
    ) -> Self {
        let path = path.into();
        let guard = guard.cloned();
        if let Some(guard) = &guard {
            guard.begin(&path);
        }
        Self { guard, path }
    }
}

impl Drop for SelfWrite {
    fn drop(&mut self) {
        if let Some(guard) = &self.guard {
            guard.complete(&self.path, false);
        }
    }
}

/// Manages the on-disk **virtual-folder** tree that backs the library-structure
/// admin routes (`/Library/VirtualFolders*`, `/Library/PhysicalPaths`).
///
/// Port of the virtual-folder surface of `ILibraryManager`
/// (`GetVirtualFolders`, `AddVirtualFolder`, `RemoveVirtualFolder`,
/// `AddMediaPath`, `UpdateMediaPath`, `RemoveMediaPath`) plus the rename +
/// library-option-update flows the `LibraryStructureController` drives directly.
///
/// In Jellyfin a "virtual folder" is a directory under
/// `ApplicationPaths.DefaultUserViewsPath`; each holds `.mblink` shortcut files
/// (one per media path, containing the target path as plain text), an optional
/// `<type>.collection` marker file, and an `options.xml` carrying the serialized
/// [`LibraryOptions`]. This trait models exactly that filesystem contract — it
/// is independent of the DB-backed item tree, so a concrete impl only needs the
/// root user-views path and is fully testable over a temp directory.
///
/// Every caller-supplied library name must denote one directory directly under
/// that root, as upstream's `FileSystemHelper.GetChildPath` enforces: a blank
/// name, `.`/`..`, an absolute path or anything with a separator never reaches
/// the filesystem. A blank name to remove or rename is a
/// [`ServiceError::InvalidInput`], as is a rename's new name that is not such a
/// folder (checked before the current name); any other such name is a
/// [`ServiceError::NotFound`] for the library being looked up. Adding a library
/// named `.` or `..` de-duplicates it to `.2`/`..2`, as upstream does.
///
/// The `refresh_library` flag and the C# `ILibraryMonitor` stop/start dance are
/// dropped: the scan pipeline and filesystem watcher are later-wave subsystems,
/// so mutations take effect on disk immediately and the caller-requested refresh
/// is a documented no-op at this seam (matching how `queue_library_scan` is a
/// no-op today).
#[async_trait]
pub trait VirtualFolderManager: Send + Sync {
    /// Lists every configured virtual folder.
    ///
    /// Port of `ILibraryManager.GetVirtualFolders`: each directory under the
    /// user-views root becomes a [`VirtualFolderInfo`] whose `Locations` are the
    /// resolved `.mblink` shortcut targets (sorted), `CollectionType` comes from
    /// the `<type>.collection` marker, and `LibraryOptions` from `options.xml`.
    /// The `ItemId`/`PrimaryImageItemId`/refresh-state fields depend on the
    /// DB-backed collection-folder rows and refresh queue, which are absent at
    /// this seam, so they are left unset (Jellyfin leaves them null too when the
    /// folder has not yet been materialized as an item).
    async fn get_virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError>;

    /// The configured libraries' names, item ids, locations, collection types
    /// and options, for per-item and per-request lookups.
    ///
    /// Upstream reads these from memory: `LibraryManager.GetLibraryOptions(item)`
    /// returns the `CollectionFolder`'s cached options, refreshed when they are
    /// saved, and `CollectionFolder.CollectionType` is an item property. An
    /// implementation may therefore serve a snapshot, as long as every change
    /// made through this manager is visible to the next call. The refresh
    /// state fields are not meaningful here; use
    /// [`get_virtual_folders`](Self::get_virtual_folders) for the dashboard.
    ///
    /// The default lists the folders afresh.
    async fn library_folders(&self) -> Result<std::sync::Arc<[VirtualFolderInfo]>, ServiceError> {
        Ok(self.get_virtual_folders().await?.into())
    }

    /// Every location the libraries list, read afresh, for deleting the folder
    /// of a location no library lists any more (`AggregateFolder.ValidateChildren`);
    /// `None` while that list cannot be known whole. A location left out of it
    /// reads as removed and takes every item under it, so `None` covers no
    /// library configured, a shortcut that did not resolve, and a library
    /// listing no location without readable options that list none either.
    /// A library created with no folder adds no location, as upstream's root
    /// reads it. The same list, after the root's own path, is the root's
    /// `PhysicalLocationsList`, so it comes in the order upstream's root
    /// gathers it: each library and each of its shortcuts as its folder lists
    /// them.
    ///
    /// The default lists the folders afresh through
    /// [`get_virtual_folders`](Self::get_virtual_folders), each library's
    /// locations sorted as that listing gives them, so not in upstream's
    /// order, and answers `None` while any library lists no location, since
    /// it cannot tell those cases apart.
    async fn locations_for_removal(&self) -> Result<Option<Vec<String>>, ServiceError> {
        let folders = self.get_virtual_folders().await?;
        if folders.is_empty() || folders.iter().any(|f| f.locations.is_empty()) {
            return Ok(None);
        }
        Ok(Some(
            folders.into_iter().flat_map(|f| f.locations).collect(),
        ))
    }

    /// Adds a virtual folder with the given name, optional collection type,
    /// media paths, and library options.
    ///
    /// Port of `ILibraryManager.AddVirtualFolder`: the name is sanitized and
    /// de-duplicated (a numeric suffix is appended when the directory already
    /// exists), each media path must exist on disk (else
    /// [`ServiceError::InvalidInput`]), the collection marker + `options.xml` are
    /// written, and one `.mblink` shortcut is created per media path.
    ///
    /// Returns the created library's `CollectionFolder` id (`None` when its
    /// folder projects none). A caller acting on the new library must use it,
    /// not `name`: sanitizing and de-duplicating can store it under another
    /// name, possibly an existing library's.
    async fn add_virtual_folder(
        &self,
        name: &str,
        collection_type: Option<CollectionTypeOptions>,
        options: &LibraryOptions,
    ) -> Result<Option<Uuid>, ServiceError>;

    /// Removes the named virtual folder (its whole directory).
    ///
    /// Port of `ILibraryManager.RemoveVirtualFolder`: a missing folder is a
    /// [`ServiceError::NotFound`] (mirroring the C# `FileNotFoundException` the
    /// controller maps to `404`).
    async fn remove_virtual_folder(&self, name: &str) -> Result<(), ServiceError>;

    /// Renames a virtual folder from `name` to `new_name`.
    ///
    /// Port of `LibraryStructureController.RenameVirtualFolder`: the source must
    /// exist ([`ServiceError::NotFound`] otherwise) and — unless the rename is a
    /// pure case change of the same path — the target must not already exist
    /// ([`ServiceError::Conflict`] otherwise). A case-only rename goes via a
    /// temporary directory, matching the C# case-insensitive handling.
    async fn rename_virtual_folder(&self, name: &str, new_name: &str) -> Result<(), ServiceError>;

    /// Removes every library row whose directory no longer exists, returning how
    /// many were removed.
    ///
    /// Port of the tail of `LibraryManager.ValidateTopLibraryFolders`: the pass
    /// that deletes a `CollectionFolder` child of the user root when
    /// `!Directory.Exists(collectionFolder.Path)`. Upstream runs it after every
    /// structural change and at the start of a library validation; implementations
    /// here call it from the mutators and the scanner does so at scan start, so a
    /// library directory that disappears behind the API's back stops haunting
    /// `/UserViews`.
    ///
    /// The default is a no-op, for seams with no item store attached.
    async fn prune_orphan_collection_folders(&self) -> Result<usize, ServiceError> {
        Ok(0)
    }

    /// Takes library `library`'s `CollectionFolder._requiresRefresh`: whether
    /// the locations or physical folders recorded on its row changed since its
    /// refresh last began, clearing it as `BeforeMetadataRefresh` does.
    ///
    /// Upstream's `CollectionFolder.RequiresRefresh` compares the stored
    /// `PhysicalLocations` and `PhysicalFolderIds` with the resolved ones, and
    /// `CreateResolveArgs` sets the flag when they differ. An implementation
    /// that records new locations on the row before any refresh reads them
    /// keeps that comparison's answer here. A library refresh in a mode other
    /// than `None` takes it, once, when it plans the library.
    ///
    /// The default has none to take.
    fn take_library_requires_refresh(&self, library: Uuid) -> bool {
        let _ = library;
        false
    }

    /// Adds a media path (and its `.mblink` shortcut) to an existing library.
    ///
    /// Port of `ILibraryManager.AddMediaPath`: the library must exist and the
    /// path must exist on disk; the shortcut is created and the path is appended
    /// to the library's `options.xml` `PathInfos`.
    async fn add_media_path(
        &self,
        virtual_folder_name: &str,
        path_info: &MediaPathInfo,
    ) -> Result<(), ServiceError>;

    /// Updates a media path's options within a library.
    ///
    /// Port of `ILibraryManager.UpdateMediaPath`: replaces the matching
    /// `PathInfos` entry (by path) in the library's `options.xml`. The library
    /// must exist.
    async fn update_media_path(
        &self,
        virtual_folder_name: &str,
        path_info: &MediaPathInfo,
    ) -> Result<(), ServiceError>;

    /// Removes a media path (and its `.mblink` shortcut) from a library.
    ///
    /// Port of `ILibraryManager.RemoveMediaPath`: deletes the shortcut that
    /// resolves to `path` and drops the matching `PathInfos` entry from
    /// `options.xml`. The library must exist ([`ServiceError::NotFound`]
    /// otherwise).
    async fn remove_media_path(
        &self,
        virtual_folder_name: &str,
        path: &str,
    ) -> Result<(), ServiceError>;

    /// Replaces a library's options wholesale.
    ///
    /// Port of the `LibraryStructureController.UpdateLibraryOptions` tail
    /// (`CollectionFolder.UpdateLibraryOptions`): looks the library up by its
    /// item id, creates a shortcut for any newly-referenced media path, then
    /// persists the supplied [`LibraryOptions`] to `options.xml`. A library id
    /// that resolves to no folder is a [`ServiceError::NotFound`]; a new media
    /// path that is empty or blank is a [`ServiceError::InvalidInput`], and
    /// nothing is written.
    ///
    /// The lookup is by name here: at this filesystem seam the DB item-id of a
    /// collection folder is not modeled, so the caller resolves the id to the
    /// folder name (its directory name) first. Passing the folder name keeps the
    /// operation self-contained.
    async fn update_library_options(
        &self,
        virtual_folder_name: &str,
        options: &LibraryOptions,
    ) -> Result<(), ServiceError>;

    /// Lists the physical (resolved) locations across every virtual folder.
    ///
    /// Port of `LibraryController.GetPhysicalPaths`
    /// (`RootFolder.Children.SelectMany(c => c.PhysicalLocations)`): the union of
    /// every virtual folder's resolved `.mblink` targets.
    async fn get_physical_paths(&self) -> Result<Vec<String>, ServiceError> {
        let mut paths = Vec::new();
        for folder in self.get_virtual_folders().await? {
            paths.extend(folder.locations);
        }
        Ok(paths)
    }
}

fn _assert_object_safe_virtual_folder_manager(_: &dyn VirtualFolderManager) {}

/// A reference to a similar item by external provider id, as a remote
/// similarity provider returns it — port of
/// `MediaBrowser.Controller.Library.SimilarItemReference`.
///
/// A remote provider knows nothing about the local library; the manager resolves
/// each reference to a library item by looking the id up in `BaseItemProviders`.
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarItemReference {
    /// The provider-id key the value is stored under (`Tmdb`,
    /// `MusicBrainzArtist`, …).
    pub provider_name: String,
    /// The provider-id value.
    pub provider_id: String,
    /// The provider's own similarity score, `0.0`–`1.0`. `None` lets the
    /// manager derive one from the reference's position in the result list.
    pub score: Option<f32>,
}

/// One page of a remote similarity provider's references — what one step of
/// the C# provider's `IAsyncEnumerable` walk yields (a TMDB results page).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SimilarItemsPage {
    /// The page's references, in the provider's order. Empty when the walk is
    /// over: no such page, the seed has no id the provider is keyed by, or the
    /// source failed.
    pub references: Vec<SimilarItemReference>,
    /// How many pages the source reports in all (TMDB's `total_pages`); the
    /// manager asks for the next page only below it.
    pub total_pages: i32,
}

/// The query options a similarity provider is handed — port of
/// `MediaBrowser.Controller.Library.SimilarItemsQuery`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimilarItemsQuery {
    /// The requesting user, when the request is user-scoped.
    pub user_id: Option<Uuid>,
    /// How many results are still wanted.
    pub limit: Option<i32>,
    /// Item ids already accounted for, which must not be returned again.
    pub exclude_item_ids: Vec<Uuid>,
    /// Artist ids to exclude (an artist's own catalog).
    pub exclude_artist_ids: Vec<Uuid>,
}

/// A similarity provider backed by an external service — port of
/// `IRemoteSimilarItemsProvider`.
///
/// Local similarity is not a trait: Ferrofin has exactly one local scorer (the
/// weighted genre/tag/people overlap query, upstream's six identically-named
/// `"Local Genre/Tag"` providers collapsed into one), so it stays inline in the
/// manager rather than behind a one-implementation seam.
#[async_trait]
pub trait RemoteSimilarItemsProvider: Send + Sync {
    /// The provider's display name — the string a library's
    /// `TypeOptions.SimilarItemProviders` lists to enable it.
    fn name(&self) -> &str;

    /// Whether this provider serves `item_kind`.
    fn supports(&self, item_kind: BaseItemKind) -> bool;

    /// Whether the provider takes part at all. One a disabled plugin supplies
    /// answers `false`: neither it nor what is cached of it is then used.
    async fn is_enabled(&self) -> bool {
        true
    }

    /// How long the manager may reuse this provider's results from disk.
    /// `None` disables caching for it. Async because upstream's
    /// `CacheDuration` reads the plugin's settings each time it is asked.
    async fn cache_duration(&self) -> Option<std::time::Duration> {
        None
    }

    /// Page `page` (1-based) of the similar-item references for `seed`.
    ///
    /// Upstream's provider is an `IAsyncEnumerable` that pages its source as
    /// it is consumed, so the manager's early stop also stops the paging. Here
    /// the manager drives the walk itself: page 1, then each next page while
    /// the last one was not empty, is below its `total_pages`, and the manager
    /// still wants references. A source with no pages answers everything on
    /// page 1 and reports one page.
    ///
    /// `seed_provider_ids` are the seed's external ids (`BaseItemProviders`),
    /// resolved by the manager: a remote provider is keyed by one of them and
    /// has no repository of its own. C# reads them off the item, which carries
    /// its `ProviderIds` dictionary in memory.
    ///
    /// Best-effort: a provider that fails returns an empty page rather than an
    /// error, matching the C# provider's `yield break` on a failed request.
    async fn similar_items_page(
        &self,
        seed: &BaseItemEntity,
        seed_provider_ids: &std::collections::HashMap<String, String>,
        query: &SimilarItemsQuery,
        page: i32,
    ) -> SimilarItemsPage;
}

fn _assert_object_safe_remote_similar_items_provider(_: &dyn RemoteSimilarItemsProvider) {}

/// Finds items similar to a seed and builds recommendation categories.
///
/// Port of `ISimilarItemsManager`. The generic `GetSimilarItemsProviders<T>` and
/// `AddParts` registry methods are dropped; similar-item results become
/// [`BaseItemEntity`] rows and recommendations [`SimilarItemsRecommendation`].
#[async_trait]
pub trait SimilarItemsManager: Send + Sync {
    /// Gets items similar to `item_id`.
    ///
    /// `Ok(None)` means the seed does not exist — C#
    /// `LibraryController.GetSimilarItems` answers `404` for it
    /// (`if (item is null) { return NotFound(); }`), which an empty `Vec` could
    /// not be told apart from. `Ok(Some(vec![]))` is the legitimate empty
    /// result: the controller's `Episode`/by-name short-circuit, or a seed
    /// nothing resembles.
    async fn get_similar_items(
        &self,
        item_id: Uuid,
        exclude_artist_ids: &[Uuid],
        user_id: Option<Uuid>,
        dto_options: &DtoOptions,
        limit: Option<i32>,
    ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError>;

    /// Builds movie recommendation categories for a user.
    async fn get_movie_recommendations(
        &self,
        user_id: Option<Uuid>,
        parent_id: Uuid,
        category_limit: i32,
        item_limit: i32,
        dto_options: &DtoOptions,
    ) -> Result<Vec<SimilarItemsRecommendation>, ServiceError>;
}

fn _assert_object_safe_similar_items_manager(_: &dyn SimilarItemsManager) {}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{
        ItemSortBy, SearchResult, SimilarItemsRecommendation, SortOrder,
        image_type_allows_multiple, sort_years,
    };
    use ferrofin_model::dto::RecommendationType;
    use ferrofin_model::entities::ImageType;
    use std::sync::Arc;

    use super::{SelfWrite, SelfWriteGuard, SelfWriteSlot};

    /// A [`SelfWriteGuard`] recording each call, in order.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<String>>);

    impl SelfWriteGuard for Recording {
        fn begin(&self, path: &str) {
            self.0.lock().unwrap().push(format!("begin {path}"));
        }
        fn complete(&self, path: &str, refresh_path: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("complete {path} {refresh_path}"));
        }
    }

    impl Recording {
        fn calls(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A [`SelfWrite`] begins when made and completes, without a refresh,
    /// when dropped; the slot forwards only once filled, and no guard is no
    /// bracketing.
    #[test]
    fn a_self_write_completes_when_dropped_and_the_slot_forwards_once_filled() {
        let slot = Arc::new(SelfWriteSlot::default());
        let guard: Arc<dyn SelfWriteGuard> = slot.clone();
        drop(SelfWrite::begin(Some(&guard), "/media/a.srt"));
        let recording = Arc::new(Recording::default());
        slot.set(recording.clone());
        {
            let _write = SelfWrite::begin(Some(&guard), "/media/b.srt");
            assert_eq!(recording.calls(), ["begin /media/b.srt"]);
        }
        drop(SelfWrite::begin(None, "/media/c.srt"));
        assert_eq!(
            recording.calls(),
            ["begin /media/b.srt", "complete /media/b.srt false"]
        );
    }

    #[test]
    fn only_backdrop_and_chapter_allow_multiple_images() {
        assert!(image_type_allows_multiple(ImageType::Backdrop));
        assert!(image_type_allows_multiple(ImageType::Chapter));
        for other in [
            ImageType::Primary,
            ImageType::Art,
            ImageType::Banner,
            ImageType::Logo,
            ImageType::Thumb,
            ImageType::Disc,
            ImageType::Box,
            ImageType::Screenshot,
            ImageType::Menu,
            ImageType::BoxRear,
            ImageType::Profile,
        ] {
            assert!(!image_type_allows_multiple(other), "{other:?}");
        }
    }

    /// `UpdatePlaybackSettings` and the reset condition (v12.2
    /// `SessionManager.cs:1009-1055`, jellyfin#16769 and #17044), for one kind
    /// (audio): `(remember, reported, stored) → (kept, changed, resets)`.
    #[test]
    fn reported_streams_keep_and_reset_as_upstream() {
        use super::ReportedStreams;
        for (remember, reported, stored, kept, changed, resets) in [
            // On: a new index is saved, the same one is no change, none keeps it.
            (true, Some(2), Some(1), Some(2), true, false),
            (true, Some(1), Some(1), Some(1), false, false),
            (true, None, Some(1), Some(1), false, false),
            (true, Some(2), None, Some(2), true, false),
            // Off: the stored index is cleared; a reported one also resets.
            (false, None, Some(1), None, true, false),
            (false, None, None, None, false, false),
            (false, Some(2), Some(1), None, true, true),
            (false, Some(2), None, None, false, true),
        ] {
            let streams = ReportedStreams {
                audio_stream_index: reported,
                subtitle_stream_index: None,
                remember_audio: remember,
                remember_subtitles: true,
            };
            let (mut audio, mut subtitle) = (stored, None);
            let case = format!("{remember} {reported:?} {stored:?}");
            assert_eq!(
                streams.apply_to(&mut audio, &mut subtitle),
                changed,
                "{case}"
            );
            assert_eq!(audio, kept, "{case}");
            assert_eq!(subtitle, None, "{case}");
            assert_eq!(streams.resets_selections(), resets, "{case}");
        }

        // Mixed: audio remembered, subtitles not, and the report names both.
        // The audio index is kept by `apply_to` and the subtitle one cleared,
        // and the report still resets both afterwards, as upstream.
        let mixed = ReportedStreams {
            audio_stream_index: Some(2),
            subtitle_stream_index: Some(4),
            remember_audio: true,
            remember_subtitles: false,
        };
        let (mut audio, mut subtitle) = (Some(1), Some(3));
        assert!(mixed.apply_to(&mut audio, &mut subtitle));
        assert_eq!((audio, subtitle), (Some(2), None));
        assert!(mixed.resets_selections());
    }

    #[test]
    fn sort_years_is_a_no_op_without_an_order() {
        // C# `GetOrderBy` returns `Array.Empty` for an absent `sortBy`, and
        // `LibraryManager.Sort` then returns its input untouched.
        let mut years = vec![2020, 2021, 2022];
        sort_years(&mut years, &[]);
        assert_eq!(years, vec![2020, 2021, 2022]);
    }

    #[test]
    fn sort_years_honours_sort_name_in_both_directions() {
        let mut years = vec![2021, 2020, 2022];
        sort_years(&mut years, &[(ItemSortBy::SortName, SortOrder::Ascending)]);
        assert_eq!(years, vec![2020, 2021, 2022]);
        sort_years(&mut years, &[(ItemSortBy::SortName, SortOrder::Descending)]);
        assert_eq!(years, vec![2022, 2021, 2020]);
    }

    #[test]
    fn sort_years_leaves_unorderable_keys_alone() {
        // A `Year` carries no runtime to sort on; upstream's comparer would
        // compare equal, which is a stable no-op.
        let mut years = vec![2022, 2020, 2021];
        sort_years(&mut years, &[(ItemSortBy::Runtime, SortOrder::Ascending)]);
        assert_eq!(years, vec![2022, 2020, 2021]);
    }

    #[test]
    fn sort_years_random_keeps_the_same_multiset() {
        let mut years = vec![2020, 2021, 2022, 2023];
        sort_years(&mut years, &[(ItemSortBy::Random, SortOrder::Ascending)]);
        years.sort_unstable();
        assert_eq!(years, vec![2020, 2021, 2022, 2023]);
    }

    #[test]
    fn search_result_holds_id_and_score() {
        let id = Uuid::nil();
        let r = SearchResult {
            item_id: id,
            score: 0.5,
        };
        assert_eq!(r.item_id, id);
        assert!((r.score - 0.5).abs() < f32::EPSILON);
    }

    /// The `if (user is not null)` block in
    /// `MediaSourceManager.GetPlaybackMediaSources` (v10.11.8
    /// Emby.Server.Implementations/Library/MediaSourceManager.cs:204-217):
    /// audio takes only `EnableAudioPlaybackTranscoding`; video takes
    /// `EnableVideoPlaybackTranscoding` AND `EnablePlaybackRemuxing`; anything
    /// else is untouched. The overwrite is unconditional — it RAISES a flag the
    /// source left false, which is exactly why an HDHomeRun source (Protocol
    /// Udp, so the direct-stream validation cleared the flag) is still reported
    /// direct-streamable by Jellyfin.
    #[test]
    fn playback_permissions_overwrite_follows_the_media_type() {
        use crate::library::PlaybackPermissions;
        use ferrofin_model::dto::MediaSourceInfo;
        let perms = PlaybackPermissions {
            video_transcoding: false,
            audio_transcoding: true,
            remuxing: true,
        };
        let cleared = || MediaSourceInfo {
            supports_transcoding: false,
            supports_direct_stream: false,
            ..MediaSourceInfo::default()
        };

        let mut video = cleared();
        perms.apply(Some("Video"), &mut video);
        assert!(
            !video.supports_transcoding,
            "EnableVideoPlaybackTranscoding"
        );
        assert!(
            video.supports_direct_stream,
            "EnablePlaybackRemuxing RAISES a flag the protocol gate cleared"
        );

        let mut audio = cleared();
        perms.apply(Some("Audio"), &mut audio);
        assert!(audio.supports_transcoding, "EnableAudioPlaybackTranscoding");
        assert!(
            !audio.supports_direct_stream,
            "the audio arm never touches SupportsDirectStream"
        );

        for media_type in [None, Some("Photo"), Some("Book"), Some("Unknown")] {
            let mut other = cleared();
            perms.apply(media_type, &mut other);
            assert!(!other.supports_transcoding && !other.supports_direct_stream);
        }
    }

    #[test]
    fn recommendation_carries_baseline_and_items() {
        let rec = SimilarItemsRecommendation {
            baseline_item_name: "Because you watched".to_owned(),
            category_id: Uuid::nil(),
            recommendation_type: RecommendationType::SimilarToLikedItem,
            items: Vec::new(),
        };
        assert_eq!(rec.baseline_item_name, "Because you watched");
        assert!(rec.items.is_empty(), "{:?}", rec.items);
    }

    /// The server a guard case runs against: `administrators` administrators
    /// and `enabled_users` enabled users, the user being saved among them.
    fn guard_state(
        was_administrator: bool,
        was_disabled: bool,
        administrators: i64,
        enabled_users: i64,
    ) -> super::PolicyGuardState {
        super::PolicyGuardState {
            was_administrator,
            was_disabled,
            administrators,
            enabled_users,
        }
    }

    fn policy(is_administrator: bool, is_disabled: bool) -> super::UserPolicy {
        super::UserPolicy {
            is_administrator,
            is_disabled,
            ..super::UserPolicy::default()
        }
    }

    #[test]
    fn the_last_administrator_cannot_be_demoted() {
        let refusal =
            super::policy_update_refusal(guard_state(true, false, 1, 3), &policy(false, false));
        assert_eq!(
            refusal,
            Some("There must be at least one user in the system with administrative access.")
        );
        assert_eq!(
            super::policy_update_refusal(guard_state(true, false, 2, 3), &policy(false, false)),
            None,
            "another administrator remains"
        );
        assert_eq!(
            super::policy_update_refusal(guard_state(true, false, 1, 3), &policy(true, false)),
            None,
            "the administrator stays one"
        );
    }

    /// Upstream checks the CURRENT administrator flag, so a save that demotes
    /// and disables an administrator in one go is refused too.
    #[test]
    fn an_administrator_cannot_be_disabled() {
        for new_admin in [true, false] {
            assert_eq!(
                super::policy_update_refusal(
                    guard_state(true, false, 2, 3),
                    &policy(new_admin, true)
                ),
                Some("Administrators cannot be disabled."),
                "new IsAdministrator {new_admin}"
            );
        }
        assert_eq!(
            super::policy_update_refusal(guard_state(false, false, 1, 3), &policy(true, true)),
            None,
            "only the current flag counts: a user promoted and disabled in one save is not refused"
        );
    }

    #[test]
    fn the_last_enabled_user_cannot_be_disabled() {
        assert_eq!(
            super::policy_update_refusal(guard_state(false, false, 1, 1), &policy(false, true)),
            Some("There must be at least one enabled user in the system.")
        );
        assert_eq!(
            super::policy_update_refusal(guard_state(false, false, 1, 2), &policy(false, true)),
            None,
            "another enabled user remains"
        );
        assert_eq!(
            super::policy_update_refusal(guard_state(false, true, 1, 1), &policy(false, true)),
            None,
            "an already disabled user is not being disabled"
        );
    }
}
