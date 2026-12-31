//! Metadata/image provider manager trait — refresh orchestration.
//!
//! Port of `MediaBrowser.Controller.Providers.IProviderManager` (the manager
//! only; the per-strategy `I*MetadataProvider` / `I*ImageProvider` / `IExternalId`
//! interfaces are intentionally **not** ported — they become match-on-item-kind
//! logic in `ferrofin-core`).
//!
//! Port rules applied:
//! - The C# `BaseItem` receivers become [`uuid::Uuid`] identity arguments; the
//!   image bytes overloads of `SaveImage` collapse to one `save_image` taking a
//!   MIME type plus owned bytes (a `Stream` cannot cross an object-safe async
//!   boundary cheaply).
//! - `AddParts` (registers the strategy interfaces that are not ported) and the
//!   `.NET` refresh events are dropped.
//! - Remote-image lookups reuse [`RemoteImageInfo`]/[`RemoteImageQuery`]/
//!   [`ImageProviderInfo`]; external-link lookups reuse
//!   [`ExternalIdInfo`]; metadata options reuse
//!   [`MetadataOptions`]/[`MetadataPluginSummary`] from `ferrofin-model`.
//! - The refresh-request/priority/update value types
//!   ([`MetadataRefreshOptions`], [`RefreshPriority`], [`ItemUpdateType`]) live
//!   under `MediaBrowser.Controller`/`.Model.Entities` and are ported here as
//!   local service-layer types. `ItemUpdateType` is a wire enum echoed in API
//!   responses and is flagged in the port report as a candidate for
//!   `ferrofin-model`.
//! - `Task<T>` → `async fn -> Result<T, ServiceError>`; `CancellationToken` /
//!   `IProgress` are dropped for v1.
//!
//! The trait is object-safe and carries a `_assert_object_safe_*` assertion.

use std::collections::HashMap;

use async_trait::async_trait;
use ferrofin_model::configuration::{MetadataOptions, MetadataPluginSummary};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::ImageType;
use ferrofin_model::providers::{
    ExternalIdInfo, ImageProviderInfo, ItemLookupInfo, RemoteImageInfo, RemoteImageQuery,
    RemoteSearchResult, SongInfo,
};
use uuid::Uuid;

use crate::error::ServiceError;

/// The priority a queued refresh runs at.
///
/// Port of `MediaBrowser.Controller.Providers.RefreshPriority`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefreshPriority {
    /// A background/idle refresh.
    #[default]
    Low,
    /// A user-visible but non-blocking refresh.
    Normal,
    /// A refresh the caller is waiting on.
    High,
}

/// How aggressively a refresh should re-fetch and overwrite metadata.
///
/// Port of the `MetadataRefreshMode` enum carried by C#
/// `MetadataRefreshOptions`; only the mode field is retained (the directory
/// service / per-provider replace flags are impl-internal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum MetadataRefreshMode {
    /// Do not refresh.
    #[default]
    None,
    /// Validate only what is already present.
    ValidationOnly,
    /// Fetch missing metadata only.
    Default,
    /// Fetch all metadata (respecting cache).
    FullRefresh,
}

/// The options driving a metadata/image refresh.
///
/// Port of `MediaBrowser.Controller.Providers.MetadataRefreshOptions`, reduced
/// to the fields the manager surface actually needs. [`Default`] mirrors the
/// C# constructor: both modes `Default` (fetch what is missing), nothing
/// replaced.
// Upstream's independent flags, one field each (`ReplaceAllMetadata`,
// `ReplaceAllImages`, `RemoveOldMetadata`, `ForceSave`,
// `RegenerateTrickplay`): they are not states of one machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MetadataRefreshOptions {
    /// How metadata should be (re)fetched.
    pub metadata_refresh_mode: MetadataRefreshMode,
    /// How images should be (re)fetched.
    pub image_refresh_mode: MetadataRefreshMode,
    /// Replace all existing metadata rather than filling gaps.
    pub replace_all_metadata: bool,
    /// Replace all existing images rather than filling gaps.
    pub replace_all_images: bool,
    /// The "Identify" result the user chose (`POST /Items/RemoteSearch/Apply`):
    /// its provider ids replace the item's and bind the fetch to that exact
    /// record, its name/year drive any fallback search (the C#
    /// `MetadataService.ApplySearchResult`).
    pub search_result: Option<RemoteSearchResult>,
    /// `MetadataRefreshOptions.RemoveOldMetadata`: do NOT re-add the item's
    /// existing metadata to the providers' result before merging it back.
    ///
    /// With `replace_all_metadata`, that turns the merge into a REPLACEMENT:
    /// every provider-supplied field no enabled fetcher re-supplied is cleared
    /// (C# `MetadataService.RefreshWithProviders` skips its "add existing
    /// metadata to provider result" `MergeData` when this is set), and with
    /// `replace_all_images` the existing images are removed first. Only the
    /// Identify flow (`POST /Items/RemoteSearch/Apply/{itemId}`) and a folder
    /// refresh with `ReplaceAllMetadata` (`ItemRefreshController`:
    /// `RemoveOldMetadata = replaceAllMetadata`) set it — picking a new record
    /// must not leave the old record's genres behind.
    pub remove_old_metadata: bool,
    /// `MetadataRefreshOptions.ForceSave`: save every refreshed item whatever
    /// the refresh changed. The scan triggers leave it off; the item-refresh
    /// route sets it by [`Self::for_item_refresh`]'s rule.
    pub force_save: bool,
    /// `MetadataRefreshOptions.RegenerateTrickplay`: replace an item's
    /// trickplay tiles during the refresh (upstream's `TrickplayProvider`
    /// honours it only in a `FullRefresh`).
    pub regenerate_trickplay: bool,
    /// `MetadataRefreshOptions.EnableRemoteContentProbe`: probe a `.strm`
    /// shortcut's remote target. A library scan never does
    /// (`FFProbeVideoInfo`: `!item.IsShortcut || EnableRemoteContentProbe`);
    /// opening an item for playback with a probe allowed does
    /// (`MediaSourceManager.GetPlaybackMediaSources`).
    pub enable_remote_content_probe: bool,
    /// `ImageRefreshOptions.IsAutomated`: `true` (the default) for a scan,
    /// `false` only for `POST /Items/{itemId}/Refresh`
    /// (`ItemRefreshController.cs:86`). A refresh that is not automated also
    /// refreshes each album's artists known only by name
    /// (`MusicAlbum.RefreshAllMetadata`, `MusicAlbum.cs:212-215`).
    pub is_automated: bool,
}

impl Default for MetadataRefreshOptions {
    fn default() -> Self {
        Self {
            metadata_refresh_mode: MetadataRefreshMode::Default,
            // `ImageRefreshOptions()` also defaults to `Default`.
            image_refresh_mode: MetadataRefreshMode::Default,
            replace_all_metadata: false,
            replace_all_images: false,
            search_result: None,
            remove_old_metadata: false,
            force_save: false,
            regenerate_trickplay: false,
            enable_remote_content_probe: false,
            // `ImageRefreshOptions()` sets `IsAutomated = true`.
            is_automated: true,
        }
    }
}

impl MetadataRefreshOptions {
    /// The options `POST /Items/{itemId}/Refresh` refreshes with — port of
    /// `ItemRefreshController.RefreshItem` (`ItemRefreshController.cs:76-89`):
    /// `ForceSave` for a full refresh of either kind or any replace,
    /// `RemoveOldMetadata` exactly when replacing all metadata, and
    /// `IsAutomated = false`.
    #[must_use]
    pub fn for_item_refresh(
        metadata_refresh_mode: MetadataRefreshMode,
        image_refresh_mode: MetadataRefreshMode,
        replace_all_metadata: bool,
        replace_all_images: bool,
        regenerate_trickplay: bool,
    ) -> Self {
        Self {
            metadata_refresh_mode,
            image_refresh_mode,
            replace_all_metadata,
            replace_all_images,
            search_result: None,
            remove_old_metadata: replace_all_metadata,
            force_save: metadata_refresh_mode == MetadataRefreshMode::FullRefresh
                || image_refresh_mode == MetadataRefreshMode::FullRefresh
                || replace_all_images
                || replace_all_metadata,
            regenerate_trickplay,
            enable_remote_content_probe: false,
            is_automated: false,
        }
    }
}

/// Which parts of an item a refresh changed.
///
/// Port of `MediaBrowser.Model.Entities.ItemUpdateType` (a `[Flags]` enum). It
/// is echoed in API responses, so it is a candidate for `ferrofin-model` — see
/// the port report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ItemUpdateType {
    /// Nothing changed.
    #[default]
    None,
    /// Metadata was imported from a local reader or media probe.
    MetadataImport,
    /// Only metadata was downloaded/updated.
    MetadataDownload,
    /// Metadata was edited (locally or imported).
    MetadataEdit,
    /// Images changed.
    ImageUpdate,
}

/// A type-erased remote metadata search request.
///
/// The C# `GetRemoteSearchResults<TItemType, TLookupType>` is generic over the
/// item type and the lookup-info type. Those generics cannot cross an
/// object-safe async boundary, so the handler collapses each concrete
/// `RemoteSearchQuery<XInfo>` into this single value: the item kind that selects
/// which remote providers apply, the shared [`ItemLookupInfo`] search criteria,
/// and the query knobs (`ItemId` reference, provider-name filter, and the
/// disabled-provider inclusion flag).
///
/// The type-specific extension fields of the concrete `*Info` types (album
/// artists, artist provider ids, contained song infos, music-video artists,
/// book series name) ride alongside the base so the per-kind fetchers
/// (MusicBrainz album/artist, …) see exactly what their C# `GetSearchResults`
/// overloads read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteSearchRequest {
    /// The kind of item being searched for (selects the applicable providers).
    pub item_kind: BaseItemKind,
    /// The shared lookup-info search criteria.
    pub search_info: ItemLookupInfo,
    /// The id of an existing item used as the search reference (nil when unset).
    pub item_id: Uuid,
    /// Restrict the search to the named provider when set.
    pub search_provider_name: Option<String>,
    /// Whether disabled providers should be included.
    pub include_disabled_providers: bool,
    /// `AlbumInfo.AlbumArtists` — the album's artists by name.
    pub album_artists: Vec<String>,
    /// `AlbumInfo.ArtistProviderIds` — the album artist's provider ids
    /// (`MusicBrainzArtist` drives the `arid:` release search).
    pub artist_provider_ids: Option<HashMap<String, String>>,
    /// `AlbumInfo.SongInfos` / `ArtistInfo.SongInfos` — the contained tracks,
    /// whose album artists / provider ids are the C# fallbacks.
    pub song_infos: Vec<SongInfo>,
    /// `MusicVideoInfo.Artists` — the music video's artists by name.
    pub artists: Vec<String>,
    /// `BookInfo.SeriesName` — the book's series.
    pub series_name: Option<String>,
    /// Whether an administrator searches. Not upstream's: a provider that may
    /// answer with more than the asking user may see, a plugin, is asked for
    /// nobody else.
    pub by_administrator: bool,
}

/// Orchestrates metadata and image refreshing for library items.
///
/// Port of `IProviderManager` (manager surface only).
#[async_trait]
pub trait ProviderManager: Send + Sync {
    /// Queues an asynchronous refresh of an item at the given priority.
    async fn queue_refresh(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
        priority: RefreshPriority,
    ) -> Result<(), ServiceError>;

    /// Refreshes an item and all of its children. An Identify's result in
    /// `options` was chosen for this item, whose ids it becomes.
    async fn refresh_full_item(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError>;

    /// Refreshes a single item, returning what changed. An Identify's result
    /// in `options` was chosen for an item above this one, whose refresh
    /// hands its options to its children (`Series.RefreshAllMetadata`): a
    /// season or an episode looks its series up by the result's ids
    /// (`ApplySearchResult`), and no item takes them as its own.
    async fn refresh_single_item(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
    ) -> Result<ItemUpdateType, ServiceError>;

    /// Holds `item_id`'s metadata for one read-modify-write of its row. The
    /// provider manager's refresh holds it from reading the row again after
    /// its fetches to its last save, a metadata edit (`POST /Items/{itemId}`)
    /// around its own load and save and then around each child row its
    /// cascade rewrites, one at a time, and the library scan around its check
    /// for an edit and the save that follows (`scan_item`), and around
    /// merging a playlist's `playlist.xml`, so none saves over another with
    /// what it loaded first. A change of a playlist or
    /// box set (its name, shares, access or members) holds it too. It and an
    /// edit keep it until the item's own files are written, so a refresh
    /// never reads one from before them. An upload
    /// ([`save_image`](Self::save_image)) holds it from its read of the item's
    /// images to its save, and a refresh of either kind around each image file
    /// it writes over or deletes and the save that follows, so neither removes
    /// a file of the other's (not yet around a drawn image, a studio's first
    /// thumb or a person's photo: gl-2317). No holder waits for a second item's
    /// lock while it holds one, and it is taken before the playlist entry
    /// lock and the database writer.
    ///
    /// Upstream needs no lock: the edit and the refresh both change the cached
    /// `BaseItem` that `LibraryManager.GetItemById` hands out, so the
    /// refresh's save carries an edit made while it ran. Ferrofin loads a row
    /// per caller instead. A manager that runs no refresh has nothing to
    /// exclude, so the default holds a lock no one else shares.
    ///
    /// A delete (`LibraryManager::delete_item`) holds it too, after the
    /// item's refresh lock ([`lock_item_refresh`](Self::lock_item_refresh)),
    /// from before it reads the row until the delete is done, so no refresh
    /// saves the deleted item back. Upstream has that window; Ferrofin closes
    /// it.
    async fn lock_item_metadata(&self, item_id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        let _ = item_id;
        std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await
    }

    /// Holds `item_id`'s refresh. The provider manager's single-item refresh
    /// holds it from its start to its last save, its fetches and image writes
    /// included, so two refreshes of one item run one after the other; a
    /// delete (`LibraryManager::delete_item`) holds it, then
    /// [`lock_item_metadata`](Self::lock_item_metadata), until the delete is
    /// done, so no refresh writes the deleted item's images or folder back.
    /// An edit never takes it. Take it before
    /// [`lock_item_metadata`](Self::lock_item_metadata), never while holding
    /// that. The default holds a lock no one else shares, as
    /// [`lock_item_metadata`](Self::lock_item_metadata)'s does.
    async fn lock_item_refresh(&self, item_id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        let _ = item_id;
        std::sync::Arc::new(tokio::sync::Mutex::new(()))
            .lock_owned()
            .await
    }

    /// Whether the refresh queue's worker is running
    /// (`ProviderManager._isProcessingRefreshQueue`): from the first queued
    /// refresh until it has finished the last one. Unlike
    /// [`get_refresh_queue`](Self::get_refresh_queue), it covers the refresh
    /// the worker has taken off the queue and is still running.
    async fn is_processing_refresh_queue(&self) -> bool {
        false
    }

    /// Downloads and stores an image for an item from a URL.
    async fn save_image_from_url(
        &self,
        item_id: Uuid,
        url: &str,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<(), ServiceError>;

    /// The local copy of a remote image row's `path`, downloaded into the
    /// server's remote-image cache on first use.
    ///
    /// Port of the download half of `LibraryManager.ConvertImageToLocal`,
    /// which `ImageController` calls for an image that is not a local file and
    /// `GuideManager.PreCacheImages` calls ahead of time: `path` may hold
    /// several `|`-separated URLs, tried in order. Upstream then rewrites the
    /// row to the downloaded file. Ferrofin leaves the row at its URL and
    /// keeps the file in a cache keyed by the URL, because the Live TV
    /// refresh compares a row's path with the listing's URL to tell whether
    /// its artwork changed: a rewritten row never matches again, so every
    /// refresh would re-download every logo and guide image.
    ///
    /// A Schedules Direct URL not cached yet is asked for only while Schedules
    /// Direct allows it
    /// ([`SchedulesDirectImages`](crate::stubs::SchedulesDirectImages)).
    ///
    /// The default has no cache.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NotFound`] when Schedules Direct must not be asked for
    /// the image (again): nothing may go on offering the row, which the guide
    /// refresh drops. [`ServiceError::Backend`] when no URL could be
    /// downloaded as an image, or no cache is wired. The error never names the
    /// URL: tuner and guide image URLs can carry credentials, and the image
    /// routes repeat it.
    async fn cached_remote_image(&self, path: &str) -> Result<String, ServiceError> {
        let _ = path;
        Err(ServiceError::backend("no remote image cache is wired"))
    }

    /// Stores caller-supplied image bytes for an item.
    async fn save_image(
        &self,
        item_id: Uuid,
        content: &[u8],
        mime_type: &str,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<(), ServiceError>;

    /// Deletes an item's image of `image_type` at `image_index` (default `0`).
    ///
    /// Port of `BaseItem.DeleteImageAsync(imageType, index)` (the fan-in target of
    /// `ImageController.DeleteItemImage`/`DeleteItemImageByIndex`): deletes a
    /// local image's on-disk file, then removes its stored row; a file that
    /// cannot be deleted fails the call with the row kept. A Chapter image is
    /// the file its chapter names, deleted with the chapter row left as it is.
    /// Shared album artwork and a Live TV channel's or programme's file
    /// outside the internal metadata directory stay. The default implementation (for
    /// stub/test managers with no image store) reports the operation as unwired;
    /// the concrete provider manager overrides it.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] from a manager without an image store, or
    /// whatever error the concrete deletion surfaces.
    async fn delete_image(
        &self,
        item_id: Uuid,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<(), ServiceError> {
        let _ = (item_id, image_type, image_index);
        Err(ServiceError::backend(
            "delete_image needs an item-image store, which this provider manager has none of",
        ))
    }

    /// Gets the remote images available for an item.
    async fn get_available_remote_images(
        &self,
        item_id: Uuid,
        query: &RemoteImageQuery,
    ) -> Result<Vec<RemoteImageInfo>, ServiceError>;

    /// Lists the remote image providers usable for an item.
    async fn get_remote_image_provider_info(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ImageProviderInfo>, ServiceError>;

    /// Persists an item's metadata, recording the update type.
    async fn save_metadata(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<(), ServiceError>;

    /// The repository save an artwork change performs
    /// (`BaseItem.UpdateToRepositoryAsync`): runs the metadata savers like
    /// [`save_metadata`](Self::save_metadata), stamps the item's save time so
    /// its Etag moves, and announces the update to library-changed listeners.
    ///
    /// The default only runs the savers (for managers without a repository).
    ///
    /// # Errors
    ///
    /// Whatever [`save_metadata`](Self::save_metadata) or the repository
    /// save surfaces.
    async fn update_to_repository(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<(), ServiceError> {
        self.save_metadata(item_id, update_type).await
    }

    /// Whether the `playlist.xml` or `collection.xml` of the playlist or box
    /// set `item` is older than the database, after a write that failed or a
    /// server that stopped before it. A refresh, or a scan, then writes the
    /// file ([`save_metadata`](Self::save_metadata), `MetadataEdit`) instead of
    /// reading it. Never for a file the server may not write.
    ///
    /// The default is `false` (for managers without that saver).
    ///
    /// # Errors
    ///
    /// Whatever the item store, the library or the configuration surfaces.
    async fn container_file_stale(
        &self,
        item: &ferrofin_db::entities::base_items::BaseItemEntity,
    ) -> Result<bool, ServiceError> {
        let _ = item;
        Ok(false)
    }

    /// `LibraryManager.UpdateImagesAsync(item)`, not forced, which
    /// `ImageController.GetItemImageInfos` runs before it lists an item's
    /// images: each local image whose size or blurhash is missing or whose
    /// file's write time moved is measured and dated by its file, and one whose
    /// file is gone is dropped. Returns whether the stored images changed.
    ///
    /// The default does nothing (for managers without an image store).
    ///
    /// # Errors
    ///
    /// Whatever the image store's read or save surfaces.
    async fn update_outdated_images(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        let _ = item_id;
        Ok(false)
    }

    /// Gets the external-id descriptors applicable to an item.
    async fn get_external_id_infos(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ExternalIdInfo>, ServiceError>;

    /// Runs a remote metadata search and returns the deduplicated candidates.
    ///
    /// Port of `IProviderManager.GetRemoteSearchResults<TItemType, TLookupType>`:
    /// gathers the `IRemoteSearchProvider`s applicable to `request.item_kind`
    /// (optionally filtered to `request.search_provider_name`), queries each with
    /// the shared lookup info, stamps every result's `SearchProviderName`, and
    /// merges duplicates by shared provider id (first hit wins; later hits only
    /// fill in missing provider ids / image url).
    ///
    /// The default implementation (stub/test managers with no fetchers
    /// registered) returns an empty `Vec`, exactly as Jellyfin returns `[]`
    /// when no provider matches; the concrete provider manager fans out over
    /// its registered TMDB/TVDB/OMDb/MusicBrainz/TheAudioDb fetchers.
    ///
    /// # Errors
    ///
    /// [`ServiceError`] if resolving the reference item or a provider query fails
    /// (individual provider failures are swallowed by the port, matching the C#
    /// which logs and continues).
    async fn remote_search(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        let _ = request;
        Ok(Vec::new())
    }

    /// Gets a summary of every registered metadata plugin.
    async fn get_all_metadata_plugins(&self) -> Result<Vec<MetadataPluginSummary>, ServiceError>;

    /// Assembles the available library options (metadata/image/subtitle/segment
    /// providers) for a library whose representative item types are `item_types`.
    ///
    /// Backs `GET /Libraries/AvailableOptions`. Defaults to an empty result so
    /// stub/test managers compile unchanged; the concrete provider manager
    /// overrides it to project the compiled-in provider registry.
    ///
    /// `is_new_library` is the request's `isNewLibrary` flag: the add-library
    /// wizard passes `true`, which changes which providers report
    /// `DefaultEnabled` (C# `IsSaverEnabledByDefault` /
    /// `IsMetadataFetcherEnabledByDefault` / `IsImageFetcherEnabledByDefault`),
    /// so a freshly created library does not silently start writing NFO
    /// sidecars or querying every remote provider.
    async fn get_library_options_info(
        &self,
        item_types: &[String],
        is_new_library: bool,
    ) -> Result<ferrofin_model::configuration::LibraryOptionsResultDto, ServiceError> {
        let _ = (item_types, is_new_library);
        Ok(ferrofin_model::configuration::LibraryOptionsResultDto::default())
    }

    /// Gets the configured metadata options for an item.
    async fn get_metadata_options(&self, item_id: Uuid) -> Result<MetadataOptions, ServiceError>;

    /// Gets the ids of items currently queued for refresh.
    async fn get_refresh_queue(&self) -> Result<Vec<Uuid>, ServiceError>;

    /// The image part of TheMovieDb's client configuration
    /// (`TmdbClientManager.GetClientConfiguration().Images`), which the TMDb
    /// settings page lists its image sizes from; `None` when TMDb's
    /// configuration has no images.
    ///
    /// # Errors
    ///
    /// When TMDb answers with no configuration, or the manager has no TMDb
    /// client to ask, as the default does.
    async fn tmdb_image_configuration(
        &self,
    ) -> Result<Option<ferrofin_model::dto::ConfigImageTypes>, ServiceError> {
        Err(ServiceError::backend(
            "this provider manager has no TheMovieDb client",
        ))
    }
}

fn _assert_object_safe_provider_manager(_: &dyn ProviderManager) {}

/// What a [`DynamicMetadataProvider`] is asked about: the item's lookup
/// info, as every remote provider of the pass is asked by it
/// (`ItemLookupInfo`). Plain data (no entity/DTO) so the seam stays stable
/// for out-of-tree implementations (the Tier-1b WASM plugin host).
#[derive(Debug, Clone, Default)]
pub struct DynamicMetadataLookup {
    /// The item's id.
    pub item_id: Uuid,
    /// The simple kind name (`Movie`, `Series`, `Episode`, …).
    pub kind: String,
    /// The item's display name.
    pub name: String,
    /// Release year, when known.
    pub production_year: Option<i32>,
    /// A season's own number, or an episode's (`IndexNumber`).
    pub index_number: Option<i32>,
    /// The last episode of a file that holds several (`IndexNumberEnd`).
    pub index_number_end: Option<i32>,
    /// An episode's season number (`ParentIndexNumber`).
    pub parent_index_number: Option<i32>,
    /// Filesystem path, when the item has one.
    pub path: Option<String>,
    /// External ids known so far, as (provider name, id) pairs: the item's
    /// own, then every id a provider that ran before this one in the same
    /// pass answered with (`MergeNewData`).
    pub provider_ids: Vec<(String, String)>,
    /// The external ids of a season's or an episode's series
    /// (`SeriesProviderIds`); empty for another kind.
    pub series_provider_ids: Vec<(String, String)>,
    /// The language the answer should be in (`MetadataLanguage`): the item's
    /// own, else its library's, else the server's. Empty in an artwork
    /// request, as the country is.
    pub language: String,
    /// The country, chosen the same way (`MetadataCountryCode`).
    pub country: String,
}

/// Someone a [`DynamicMetadataResult`] credits, as upstream's `PersonInfo`.
#[derive(Debug, Clone, Default)]
pub struct DynamicPerson {
    /// The person's name.
    pub name: String,
    /// The character played, or the job done.
    pub role: Option<String>,
    /// The kind of credit, by its `PersonKind` name (`Actor`, `Director`, …;
    /// any other is an unknown kind).
    pub kind: String,
    /// The person's external ids, as (provider name, id) pairs.
    pub provider_ids: Vec<(String, String)>,
    /// A photo the server may download for a person who has none: an
    /// `http(s)` address the implementation has checked it may use.
    pub image_url: Option<String>,
}

/// Metadata a dynamic provider contributes: one remote provider's answer
/// (upstream's `MetadataResult` with `HasMetadata`). The scanner folds it
/// into the pass's result at the provider's rank, exactly like a built-in
/// provider's answer (`ExecuteRemoteProviders`' `MergeData(result, temp, [],
/// false, false)`): a field an answer from a provider ranked above it
/// already filled stands, an empty one takes this answer's value, and the
/// list fields that union (studios, tags) union. The pass's result is then
/// merged onto the stored item by the refresh mode, as every provider's is.
#[derive(Debug, Clone, Default)]
pub struct DynamicMetadataResult {
    /// The title.
    pub name: Option<String>,
    /// The title in the original language.
    pub original_title: Option<String>,
    /// The title to sort by, where the item has none set
    /// (`ForcedSortName`).
    pub sort_name: Option<String>,
    /// Plot/description text.
    pub overview: Option<String>,
    /// Release year.
    pub production_year: Option<i32>,
    /// When it first came out, or was first broadcast.
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    /// End date.
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    /// Community rating on the 0–10 scale.
    pub community_rating: Option<f64>,
    /// Critics' rating, in percent.
    pub critic_rating: Option<f64>,
    /// Genre names (taken only where no provider ranked above supplied any).
    pub genres: Vec<String>,
    /// External ids to record, as (provider name, id) pairs. An id of a name
    /// a provider ranked above already answered with stands.
    pub provider_ids: Vec<(String, String)>,
    /// Tagline.
    pub tagline: Option<String>,
    /// Studio names (unioned with the other answers').
    pub studios: Vec<String>,
    /// Tag names (unioned with the other answers').
    pub tags: Vec<String>,
    /// Parental rating.
    pub official_rating: Option<String>,
    /// Cast and crew, in billing order (taken only where no provider ranked
    /// above credited anybody; otherwise they complete the people already
    /// credited, by name: role, photo and ids). Empty means no answer.
    pub people: Vec<DynamicPerson>,
}

/// A dynamically-registered remote metadata provider — the seam Tier-1b WASM
/// plugins implement (`metadata-lookup` in the `ferrofin:plugin` world).
///
/// An item's refresh — the scanner's, or the provider manager's for an item
/// with no file of its own — runs it as one of the item kind's remote providers
/// (`IRemoteMetadataProvider`), in the same fold as the built-in ones
/// (`MetadataService.ExecuteRemoteProviders`), at its rank in upstream's
/// order (`ProviderManager.GetMetadataProvidersInternal`):
///
/// 1. the position of its [`name`](Self::name) in the library's
///    `MetadataFetcherOrder` for the kind (else the server-wide one; a
///    provider the order leaves out ranks last);
/// 2. its default order: upstream's `GetDefaultOrder` 50 for a provider that
///    declares no `IHasOrder`, as a plugin cannot declare one — after
///    TheMovieDb's movie, series and episode providers (1), OMDb (2, its
///    episode provider 1), MusicBrainz (0) and TheAudioDB (1). The scanner
///    and the library-options lists read it from one table
///    (`ferrofin_providers::library_options::DEFAULT_ORDER`);
/// 3. registration, Ferrofin's tie rule: these sources first (in
///    registration order), compiled-in extensions second, the built-in
///    providers last — as Jellyfin registers its plugins' providers before
///    the server's — so a plugin precedes TheTVDB and TheMovieDb's season
///    provider (also 50) where the order ranks them alike.
///
/// Ranked first, its answer wins every field it fills among the remote
/// providers (what the item's local readers found still comes first);
/// ranked after another provider, it fills only what that one left empty.
/// It reports no answer
/// language, so the fold counts its answer as one in the preferred language
/// (`MatchesPreferredLanguage`): its overview or tagline replaces one an
/// earlier provider supplied only as another-language fallback (OMDb's and
/// TheAudioDB's English in a library of another language).
///
/// Implementations must be cheap to call with `None`-meaning results: most
/// items are none of a given provider's business.
#[async_trait]
pub trait DynamicMetadataProvider: Send + Sync {
    /// A stable display name for logs (typically the plugin name). For a
    /// [`library_gated`](Self::library_gated) provider, the name the
    /// library-options fetcher lists advertise and `MetadataFetcherOrder`
    /// stores.
    fn name(&self) -> &str;

    /// Whether this source is a NAMED provider the admin manages per
    /// library (its [`name`](Self::name) appears in the library-options
    /// fetcher lists). A gated source runs only where the library's
    /// `TypeOptions` (or the server-wide options) enable it, at its rank in
    /// the saved order. An ungated source appears in no list, so the admin
    /// can neither turn it off nor rank it: it always runs, ranked as a
    /// provider the order leaves out. Default: ungated.
    fn library_gated(&self) -> bool {
        false
    }

    /// Whether the plugin behind this source is enabled. The library-options
    /// fetcher lists leave a disabled plugin's source out, as upstream's
    /// `PluginManager.LoadAssemblies` never loads a disabled plugin. Default:
    /// `true`.
    async fn is_enabled(&self) -> bool {
        true
    }

    /// Offers metadata for one item, or `Ok(None)` when this source has
    /// nothing to contribute.
    ///
    /// # Errors
    /// Provider-internal failure. The refresh counts it as a provider failure
    /// (the refresh is not recorded as complete, so the next one asks
    /// again), logs it and runs the remaining providers (one bad source
    /// never fails a scan or a refresh).
    async fn lookup(
        &self,
        item: &DynamicMetadataLookup,
    ) -> Result<Option<DynamicMetadataResult>, ServiceError>;

    /// The image types this source can supply for an item of `kind`
    /// (`IRemoteImageProvider.GetSupportedImages`). A source with none for the
    /// kind is never asked for [`images`](Self::images) of one. Default: none.
    fn image_types(&self, kind: &str) -> &[ferrofin_model::entities::ImageType] {
        let _ = kind;
        &[]
    }

    /// The artwork this source offers for `item`, the best of each type first
    /// (`IRemoteImageProvider.GetImages`). The caller picks by the library's
    /// limits and gets each pick from [`download_image`](Self::download_image).
    /// Default: no artwork.
    ///
    /// # Errors
    /// Provider-internal failure, counted as one of [`lookup`](Self::lookup).
    async fn images(
        &self,
        item: &DynamicMetadataLookup,
    ) -> Result<Vec<ferrofin_model::providers::RemoteImageInfo>, ServiceError> {
        let _ = item;
        Ok(Vec::new())
    }

    /// How long somebody choosing an image waits for [`images`](Self::images),
    /// this source's earlier work included. Default: 30 seconds.
    fn answer_limit(&self) -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }

    /// Downloads an address of [`images`](Self::images), as this source may
    /// reach it: a WASM plugin only its own destinations
    /// (`IRemoteImageProvider.GetImageResponse`). `None` when the address gives
    /// no image, now or later; the caller tries the next one.
    ///
    /// # Errors
    /// No answer to go on. The caller leaves the image type out this time, and
    /// the refresh counts it as a provider failure.
    async fn download_image(&self, url: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        let _ = url;
        Ok(None)
    }
}

fn _assert_object_safe_dynamic_metadata_provider(_: &dyn DynamicMetadataProvider) {}

/// The providers that draw an item's Primary from other items' artwork: a
/// genre's, music genre's, playlist's or user view's collage, a photo album's
/// or folder's copied image.
///
/// Port of upstream's `BaseDynamicImageProvider<T>` family as an item refresh
/// runs it: an `ICustomMetadataProvider` that is also an `IForcedProvider` and
/// an `IHasItemChangeMonitor` (`MetadataService.GetProviders`). The library
/// scan calls the implementation directly; this is the seam the provider
/// manager, below it in the crate graph, and the user-view manager's view
/// refresh reach it through.
#[async_trait]
pub trait GeneratedImageProvider: Send + Sync {
    /// `FetchAsync` for one item: draws its Primary and reports
    /// [`ItemUpdateType::ImageUpdate`], or reports [`ItemUpdateType::None`] for
    /// a kind no provider supports, a Primary outside the item's metadata
    /// folder (remote, or a local file elsewhere, such as an upload saved
    /// beside a genre's or playlist's path), or an item with nothing to draw
    /// from.
    ///
    /// `force` is the refresh's `runAllProviders`; without it the provider
    /// draws only when its `HasChanged` gate opens (no Primary yet, or the
    /// generated file changed on disk). The caller skips a locked item, as
    /// `MetadataService.RefreshWithProviders` does: the provider itself does
    /// not look at the lock.
    ///
    /// # Errors
    ///
    /// A repository read/write failure, an unwritable art folder, or a
    /// collage the image processor could not composite.
    async fn refresh_generated_image(
        &self,
        item: &ferrofin_db::entities::base_items::BaseItemEntity,
        force: bool,
    ) -> Result<ItemUpdateType, ServiceError>;
}

fn _assert_object_safe_generated_image_provider(_: &dyn GeneratedImageProvider) {}

/// What an item's refresh stores as its parental score.
///
/// Port of `BaseItem.OnMetadataChanged`, which `LibraryManager.UpdateItemsAsync`
/// runs before every save and `MetadataService.BeforeSave` on every refresh:
/// `GetParentalRatingScore`, the item's custom rating,
/// else its official rating, each found along its display chain
/// (`CustomRatingForComparison`, `OfficialRatingForComparison`), scored
/// against its `GetPreferredMetadataCountryCode()`. The library scan and a
/// metadata edit call the implementation directly; this is the seam the
/// provider manager and the Live TV guide refresh, below it in the crate
/// graph, reach it through.
#[async_trait]
pub trait ParentalRatingScorer: Send + Sync {
    /// Sets each row's `InheritedParentalRatingValue` and
    /// `InheritedParentalRatingSubValue` (both `None` when nothing in its
    /// display chain is rated, or the rating has no score), and the
    /// `UnratedType` its kind blocks under, from the row as passed and its
    /// ancestors as stored.
    ///
    /// # Errors
    ///
    /// A storage read failure, or a parent chain that loops.
    async fn update_rating_scores(
        &self,
        items: &mut [ferrofin_db::entities::base_items::BaseItemEntity],
    ) -> Result<(), ServiceError>;
}

fn _assert_object_safe_parental_rating_scorer(_: &dyn ParentalRatingScorer) {}

#[cfg(test)]
mod tests {
    use super::{ItemUpdateType, MetadataRefreshMode, MetadataRefreshOptions, RefreshPriority};

    #[test]
    fn enums_default_to_the_no_op_variant() {
        assert_eq!(RefreshPriority::default(), RefreshPriority::Low);
        assert_eq!(MetadataRefreshMode::default(), MetadataRefreshMode::None);
        assert_eq!(ItemUpdateType::default(), ItemUpdateType::None);
    }

    #[test]
    fn refresh_options_default_mirrors_the_c_sharp_constructor() {
        let o = MetadataRefreshOptions::default();
        assert!(!o.replace_all_metadata);
        assert!(!o.replace_all_images);
        // `new MetadataRefreshOptions(directoryService)` sets the metadata
        // mode to `Default`, and its base `ImageRefreshOptions()` constructor
        // sets `ImageRefreshMode = Default` too (`ImageRefreshOptions.cs:14`).
        assert_eq!(o.metadata_refresh_mode, MetadataRefreshMode::Default);
        assert_eq!(o.image_refresh_mode, MetadataRefreshMode::Default);
        assert!(o.search_result.is_none());
        assert!(!o.force_save);
        assert!(!o.regenerate_trickplay);
    }

    /// `ItemRefreshController.cs:76-89`: `ForceSave` is any full refresh or
    /// any replace, `RemoveOldMetadata` is `replaceAllMetadata`. The three
    /// dashboard choices (`refreshdialog.js:76-90`) map as the plan's table.
    #[test]
    fn item_refresh_options_follow_the_controller_rule() {
        use MetadataRefreshMode::{Default, FullRefresh, None as NoRefresh};
        let scan = MetadataRefreshOptions::for_item_refresh(Default, Default, false, false, false);
        assert!(!scan.force_save && !scan.remove_old_metadata);
        let missing =
            MetadataRefreshOptions::for_item_refresh(FullRefresh, FullRefresh, false, true, true);
        assert!(missing.force_save && !missing.remove_old_metadata);
        assert!(missing.replace_all_images && missing.regenerate_trickplay);
        let replace =
            MetadataRefreshOptions::for_item_refresh(FullRefresh, FullRefresh, true, false, false);
        assert!(replace.force_save && replace.remove_old_metadata);
        // The route's own defaults (`None`/`None`) save nothing by force.
        let bare =
            MetadataRefreshOptions::for_item_refresh(NoRefresh, NoRefresh, false, false, false);
        assert!(!bare.force_save);
        assert!(
            MetadataRefreshOptions::for_item_refresh(NoRefresh, FullRefresh, false, false, false)
                .force_save
        );
        assert!(
            MetadataRefreshOptions::for_item_refresh(NoRefresh, NoRefresh, false, true, false)
                .force_save
        );
    }
}
