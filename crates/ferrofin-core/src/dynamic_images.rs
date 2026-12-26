//! Dynamic image providers — the collages Jellyfin composes for items that have
//! no artwork of their own.
//!
//! Port of `Emby.Server.Implementations/Images/BaseDynamicImageProvider.cs` and
//! the concrete providers deriving from it:
//!
//! | C# provider                 | Item kind    | Sources (`GetItemsWithImages`)                                   |
//! |-----------------------------|--------------|-------------------------------------------------------------------|
//! | `GenreImageProvider`        | `Genre`      | 4 random `Series`/`Movie` carrying the genre, with a Primary      |
//! | `MusicGenreImageProvider`   | `MusicGenre` | 4 random `MusicAlbum`/`MusicVideo`/`Audio` with the genre + Primary |
//! | `PlaylistImageProvider`     | `Playlist`   | the playlist's members (episode → its series, song → its album)   |
//! | `PhotoAlbumImageProvider`   | `PhotoAlbum` | the album's first child with a Primary (`BaseFolderImageProvider`) |
//! | `MusicAlbumImageProvider`   | `MusicAlbum` | the album's first child that is no folder, with a Primary (`BaseFolderImageProvider`) |
//! | `FolderImageProvider`       | any `Folder` | the folder's first descendant with a Primary (`BaseFolderImageProvider`) |
//! | `ArtistImageProvider`       | `MusicArtist`| none — upstream returns `Array.Empty` (see [`ArtistSources`])       |
//! | `DynamicImageProvider`      | `UserView`   | a movies, TV shows or playlists view's movies, series or playlists, for its user |
//!
//! `CollectionFolderImageProvider` (the library tiles) is ported separately by
//! the scanner's `refresh_library_images`. `DynamicImageProvider` draws the
//! views the user-view manager stores for a user (a grouped Movies or TV Shows
//! view, the Playlists view) when the view's refresh runs it, in the
//! background as upstream queues that refresh; no library pass draws a view.
//!
//! `FolderImageProvider` is the generic-folder arm: it `Supports` every
//! `Folder` that is not a `PhotoAlbum`/`MusicAlbum` and not
//! [`is_top_parent`](crate::kinds::is_top_parent) (`FolderImageProvider.cs:21-33`),
//! which is what gives the `UserRootFolder` and the `AggregateFolder` a Primary
//! while leaving the playlists folder and the physical library folders without
//! one. Like the photo album it goes through `CreateSingleImage`, **not** a
//! collage: verified by md5 on a live 10.11.8 pair, the user root's
//! `poster.png` is a byte-identical COPY of the `Movies (synth)` library tile,
//! which is where its 960×540 (`PrimaryImageAspectRatio` 1.7778) comes from.
//!
//! Every provider here supports only `ImageType.Primary`, and the base class
//! routes every kind to `CreateSquareCollage` — a [`SQUARE_COLLAGE_SIZE`]-pixel
//! square 2×2 tile — except the music and photo albums, whose
//! `BaseFolderImageProvider` copies the single source image verbatim
//! (`CreateSingleImage`), and a view, which `DynamicImageProvider` draws as a
//! 960×540 thumb collage (`CreateThumbCollage`) of one source. A music album
//! with no image of its own (no `folder.jpg` beside it, no upload) takes a
//! copy of its first track's cover, in its own art folder whatever "Save
//! artwork into media folders" says (`FetchToFileInternal` saves with
//! `saveLocallyWithMedia: false`).
//!
//! The source image preference is upstream's `GetStripCollageImagePaths`:
//! Primary, then Thumb, with a Backdrop before both for a `UserView` (and for
//! the library tiles' `CollectionFolder`).
//!
//! # When an image is (re)generated
//!
//! `BaseDynamicImageProvider.HasChanged` + `FetchAsync`, per item:
//!
//! - a locked item → never touched (`RefreshWithProviders` returns before
//!   its custom providers);
//! - no Primary yet → generate iff the provider finds at least one source;
//! - a Primary that is a remote URL, or a local file **outside** the item's
//!   internal metadata folder (a local `folder.jpg`) → never touched. That
//!   includes a user upload to a genre, music genre or playlist whose path is
//!   in the server's own data or metadata directory, which `ImageFileSaver`
//!   stores beside that path, as `ImageSaver` does;
//! - a Primary inside the metadata folder (a generated one; an upload to a
//!   photo album, folder or playlist file in a library that does not save
//!   artwork into media folders, since nothing is written into a media folder
//!   without that opt-in; or an upload to a playlist created here, which has
//!   no path of its own to save beside) →
//!   regenerated only when the file's modification time no longer matches the
//!   recorded `DateModified` (`HasChangedByDate`; an upload records its file's
//!   time; never for a music album, `BaseFolderImageProvider.HasChangedByDate`),
//!   or when the refresh is forced (`FullRefresh` /
//!   `ReplaceAllMetadata`, [`DynamicImageProviders::refresh_item`] with
//!   `force`), which draws over such an upload (as upstream does for a photo
//!   album or folder; upstream saves every playlist's upload beside its path,
//!   inside a media library too, which Ferrofin deliberately does not).
//!
//! The pass runs at the end of every library validation that was not
//! cancelled — a rescan that changed nothing included, since a genre or a
//! playlist the metadata editor or `POST /Playlists` created is no scan
//! change. It first draws the music and photo albums, folders and playlist
//! files the validation's walk refreshed, forced where that refresh ran every
//! provider (a first refresh, a changed folder, an overdue interval), then
//! goes over every other supported row, each gated by the rule above
//! ([`DynamicImageProviders::refresh_all_between`], which serves the scan's
//! item-refresh lane between two rows). The two root folders are refreshed
//! instead at the validation's opening, before any library is walked, as
//! upstream's `ValidateTopLibraryFolders` refreshes them
//! ([`DynamicImageProviders::refresh_roots_between`]).
//!
//! An item refresh runs the provider too, as upstream's `MetadataService`
//! runs a custom provider: not with metadata mode `None`, forced when the
//! refresh runs every provider (`runAllProviders`: "Replace all metadata",
//! a full refresh, a first, changed or overdue refresh), and otherwise
//! behind the gate above.
//!
//! - A genre, music genre or playlist refreshes through the provider
//!   manager, which reaches these providers through
//!   [`GeneratedImageProvider`].
//! - A photo album or folder refreshes through a scan of its path; that
//!   scan's closing passes draw every photo album, folder and playlist file it
//!   refreshed ([`DynamicImageProviders::refresh_rows_between`]). The draw is
//!   the last of those rows' providers, so it writes the `DateLastRefreshed`
//!   stamp the rest of the refresh left it, unless it failed, and re-saves a
//!   row whose image it drew, as upstream's one `RefreshMetadata` does.
//! - A library's or the root's refresh validates whole libraries the same
//!   way, and also redraws the library tiles; the user root's reaches its
//!   own image too, and the `AggregateFolder`'s its own and the user root's
//!   ([`DynamicImageProviders::refresh_roots_between`]).
//!   The walk plans neither, so each is forced as its own refresh plan says
//!   (`unwalked_refresh_plan`):
//!   by the refresh's options, or by its own first or overdue refresh. The
//!   `AggregateFolder`'s refresh then refreshes the playlists of its
//!   `PlaylistsFolder` through the provider manager.
//!
//! Upstream's `GenresValidator`
//! only refreshes genres it is seeing for the first time, so a genre whose
//! movies gained posters *after* it was created stays blank there until a
//! manual refresh; Ferrofin re-evaluates the (cheap) `HasChanged` gate each
//! scan instead, and the two converge on the same image once one exists.

use ferrofin_util::directory_path::DirectoryPath;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::datetime_to_db;
use ferrofin_model::data::{BaseItemKind, CollectionType};
use ferrofin_model::dto::SortOrder;
use ferrofin_model::entities::ImageType;
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_traits::drawing::ImageProcessor;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::options::{
    ImageCollageOptions, InternalItemsQuery, ItemImageInfo, live_tv_image_is_internal,
};
use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository};
use ferrofin_traits::providers::{GeneratedImageProvider, ItemUpdateType, MetadataRefreshOptions};
use uuid::Uuid;

use crate::item_type_lookup::kind_from_type_name;
use crate::library_scan::off_runtime;
use crate::refresh_plan::{PassOutcome, RefreshRequest};

/// Edge length of the square collage every provider here draws — upstream's
/// `BaseDynamicImageProvider.CreateSquareCollage` (`600, 600`).
pub const SQUARE_COLLAGE_SIZE: i32 = 600;

/// How many source items the genre providers sample —
/// `GenreImageProvider`/`MusicGenreImageProvider` (`Limit = 4`).
pub const GENRE_COLLAGE_SOURCES: i32 = 4;

/// The square collage is a 2×2 grid (`StripCollageBuilder.BuildSquareCollage`),
/// so four source images fill it; collecting more changes nothing.
const SQUARE_COLLAGE_TILES: usize = 4;

/// The size of the thumb collage `DynamicImageProvider.CreateImage` draws for
/// a view: `CreateThumbCollage(item, itemsWithImages, outputPath, 960, 540)`.
const THUMB_COLLAGE_SIZE: (i32, i32) = (960, 540);

/// The image file extensions `SaveImage` may have left behind for an earlier
/// Primary of the same item; a regeneration replaces all of them.
const ART_FILE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif"];

/// Which dynamic image provider applies to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicImageKind {
    /// `GenreImageProvider`.
    Genre,
    /// `MusicGenreImageProvider`.
    MusicGenre,
    /// `PlaylistImageProvider`.
    Playlist,
    /// `PhotoAlbumImageProvider`.
    PhotoAlbum,
    /// `MusicAlbumImageProvider`.
    MusicAlbum,
    /// `ArtistImageProvider` — supported, but upstream gives it no sources.
    MusicArtist,
    /// `FolderImageProvider` — a generic folder that is not a top parent.
    Folder,
    /// `DynamicImageProvider` — a movies, TV shows or playlists view.
    UserView,
}

impl DynamicImageKind {
    /// The provider for a stored row, by its `BaseItems.Type`; `None` for
    /// kinds no dynamic provider `Supports`.
    #[must_use]
    pub fn for_entity(entity: &BaseItemEntity) -> Option<Self> {
        match kind_from_type_name(&entity.type_)? {
            BaseItemKind::Genre => Some(Self::Genre),
            BaseItemKind::MusicGenre => Some(Self::MusicGenre),
            BaseItemKind::Playlist => Some(Self::Playlist),
            BaseItemKind::PhotoAlbum => Some(Self::PhotoAlbum),
            BaseItemKind::MusicAlbum => Some(Self::MusicAlbum),
            BaseItemKind::MusicArtist => Some(Self::MusicArtist),
            // `FolderImageProvider : BaseFolderImageProvider<Folder>` — every
            // `Folder`, minus the two album kinds handled above and minus the
            // top parents, which `DynamicImageProviders::folder_supported`
            // filters (it needs the parent row, which this pure lookup has
            // not got).
            //
            // These three kinds are the WHOLE of upstream's set, not a
            // narrowing of it. `FolderImageProvider.Supports` reads as though it
            // accepted `Season`/`Series`/`BoxSet`/`Playlist` too, but it is an
            // `ICustomMetadataProvider<Folder>`, and `ProviderManager`
            // dispatches by `_metadataProviders.OfType<IMetadataProvider<T>>()`
            // with `T` bound to the item's `MetadataService` type
            // (ProviderManager.cs:440-459) — an invariant generic. 10.11.8 ships
            // an exact `MetadataService<…>` for Season, Series, BoxSet,
            // Playlist, CollectionFolder, MusicAlbum, MusicArtist, PhotoAlbum
            // and UserView, so `FolderMetadataService` (`T = Folder`) only ever
            // takes the Folder subclasses that have NO service of their own:
            // `Folder`, `AggregateFolder`, `UserRootFolder` and
            // `BasePluginFolder` — and the last is excluded anyway by
            // `IsTopParent` (BaseItem.cs:733-757).
            //
            // Confirmed on the batch pair: 10.11.8 serves NO `ImageTags.Primary`
            // for any Series, Season, BoxSet or plain Folder on the fixture,
            // only for the two roots (and for Playlists, which is
            // `PlaylistImageProvider`, handled above).
            BaseItemKind::Folder | BaseItemKind::UserRootFolder | BaseItemKind::AggregateFolder => {
                Some(Self::Folder)
            }
            // `DynamicImageProvider.Supports`: `IsUsingCollectionStrip`.
            BaseItemKind::UserView => matches!(
                crate::user_view_repository::view_type_of(entity.data.as_deref()).as_deref(),
                Some("movies" | "tvshows" | "playlists")
            )
            .then_some(Self::UserView),
            _ => None,
        }
    }
}

/// Port of `ArtistImageProvider.GetItemsWithImages`: it returns
/// `Array.Empty<BaseItem>()` — the album-sampling query is commented out
/// upstream ("enable this when `BaseDynamicImageProvider` objects are
/// configurable") — so an artist never gets a generated Primary. Kept as a
/// named, tested no-op so the port is explicit rather than an omission.
pub struct ArtistSources;

impl ArtistSources {
    /// The artist's collage sources: always none.
    #[must_use]
    pub fn image_paths() -> Vec<String> {
        Vec::new()
    }
}

/// The kinds the scan-time pass draws, in order. A music album copies its
/// track's cover before the music-genre and playlist collages sample album
/// covers, as upstream draws an album's in its refresh, before the
/// validators and playlists that follow the walk.
const PASS_KINDS: &[BaseItemKind] = &[
    BaseItemKind::MusicAlbum,
    BaseItemKind::Genre,
    BaseItemKind::MusicGenre,
    BaseItemKind::Playlist,
    BaseItemKind::PhotoAlbum,
    // `FolderImageProvider`.
    BaseItemKind::Folder,
];

/// What one pass over the library produced.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DynamicImageReport {
    /// Rows the pass looked at.
    pub examined: usize,
    /// Rows whose Primary was (re)generated.
    pub generated: usize,
}

/// A row an item refresh reached, whose generated Primary
/// [`DynamicImageProviders::refresh_rows_between`] draws as the last of its
/// providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshedRow {
    /// The item.
    pub id: Uuid,
    /// Its refresh runs every provider (`runAllProviders`), which forces the
    /// draw.
    pub force: bool,
    /// The rest of its refresh earned its `DateLastRefreshed` stamp and left
    /// it to the draw, which writes it unless it fails.
    pub stamp: bool,
    /// The rest of its refresh saved its row. Otherwise the stamp is written
    /// only with a drawn image, whose save it rides on.
    pub saved: bool,
}

/// What [`DynamicImageProviders::refresh_all_between`] awaits between two
/// rows.
pub type BetweenFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

/// The dynamic image providers over the item repository + persistence seams.
///
/// One value serves every kind; [`refresh_all_between`](Self::refresh_all_between) is the
/// scan-time pass and [`refresh_item`](Self::refresh_item) the single-item
/// `FetchAsync`.
pub struct DynamicImageProviders {
    items: Arc<dyn ItemRepository>,
    persistence: Arc<dyn ItemPersistenceService>,
    processor: Arc<dyn ImageProcessor>,
    /// The item-art root (`{metadata}/library`); an item's folder is
    /// [`own_art_dir`], the same layout the scanner's downloads and the
    /// image-upload endpoint use, so an upload of another type survives and a
    /// rescan re-adopts the generated file.
    metadata_dir: DirectoryPath,
    /// The users a view's collage is drawn for (`DynamicImageProvider` queries
    /// the view as its `UserId`). `None` in the library scan's passes, which
    /// draw no view.
    users: Option<Arc<dyn UserManager>>,
}

#[async_trait::async_trait]
impl GeneratedImageProvider for DynamicImageProviders {
    async fn refresh_generated_image(
        &self,
        item: &BaseItemEntity,
        force: bool,
    ) -> Result<ItemUpdateType, ServiceError> {
        // The scan pass's guard: without a collage-capable encoder no
        // provider here draws anything.
        if !self.processor.supports_image_collage_creation() {
            return Ok(ItemUpdateType::None);
        }
        self.refresh_item(item, force).await
    }
}

impl std::fmt::Debug for DynamicImageProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicImageProviders")
            .field("metadata_dir", &self.metadata_dir)
            .finish_non_exhaustive()
    }
}

impl DynamicImageProviders {
    /// Wires the providers over the repositories, the image processor that
    /// composites the collage, and the item-art root.
    #[must_use]
    pub fn new(
        items: Arc<dyn ItemRepository>,
        persistence: Arc<dyn ItemPersistenceService>,
        processor: Arc<dyn ImageProcessor>,
        metadata_dir: impl Into<DirectoryPath>,
    ) -> Self {
        Self {
            items,
            persistence,
            processor,
            metadata_dir: metadata_dir.into(),
            users: None,
        }
    }

    /// Wires the user manager a view's collage is queried through (see the
    /// `users` field). Called by the composition root.
    #[must_use]
    pub fn with_users(mut self, users: Arc<dyn UserManager>) -> Self {
        self.users = Some(users);
        self
    }

    /// A library validation's two dynamic image passes with nothing left out
    /// and no pause between rows: the root folders at its opening
    /// ([`refresh_roots_between`](Self::refresh_roots_between), default
    /// options), then [`refresh_all_between`](Self::refresh_all_between).
    ///
    /// # Errors
    ///
    /// As those two.
    #[cfg(test)]
    pub async fn refresh_all(&self) -> Result<DynamicImageReport, ServiceError> {
        let nothing = || -> BetweenFuture<'_> { Box::pin(async {}) };
        let roots = self
            .refresh_roots_between(
                &[BaseItemKind::AggregateFolder, BaseItemKind::UserRootFolder],
                &MetadataRefreshOptions::default(),
                &nothing,
            )
            .await?;
        let rest = self
            .refresh_all_between(&std::collections::HashSet::new(), &nothing)
            .await?;
        Ok(DynamicImageReport {
            examined: roots.examined + rest.examined,
            generated: roots.generated + rest.generated,
        })
    }

    /// The scan-time pass: evaluates every supported row and (re)generates
    /// the Primaries whose `HasChanged` gate opens, awaiting `between` before
    /// each row — the library scan serves its priority lane there — and
    /// leaving out the rows in `done` (the ones a forced pass already drew).
    ///
    /// Cost is bounded by the gate: a row with a current generated image costs
    /// its share of one image-row read per window and a `stat` per file; only
    /// rows without a Primary run their provider's (`LIMIT`ed) source query. Per-row failures are logged and
    /// skipped — one unreadable poster must not lose every other collage.
    ///
    /// `Genre` and `MusicGenre` are separate rows, as upstream keeps them: a
    /// scan writes a `Genre` row for a non-music item's genre and a `MusicGenre`
    /// row for a music item's, each under the id Jellyfin derives from its path
    /// (gl-1597), so a name used by both a movie and an album has two rows and
    /// two Primaries. An adopted database's rows keep Jellyfin's ids.
    ///
    /// The two root folders are not here: library validation refreshes them
    /// at its opening ([`refresh_roots_between`](Self::refresh_roots_between)).
    ///
    /// # Errors
    ///
    /// Only when a supported kind's id list, or a window of its rows or of
    /// their images, cannot be read; a failure on one row is logged and the
    /// pass continues.
    pub async fn refresh_all_between<'b>(
        &self,
        done: &std::collections::HashSet<Uuid>,
        between: &'b (dyn Fn() -> BetweenFuture<'b> + Send + Sync),
    ) -> Result<DynamicImageReport, ServiceError> {
        let report = self
            .refresh_kinds_between(PASS_KINDS, done, between)
            .await?;
        tracing::debug!(
            examined = report.examined,
            generated = report.generated,
            "dynamic image pass finished"
        );
        Ok(report)
    }

    /// The Primaries of the root folders of `kinds`, in that order, each
    /// forced when its refresh plan runs every provider (`runAllProviders`:
    /// the `options`, or the row's own first refresh at `Default` or above),
    /// else gated, and its `DateLastRefreshed` stamped as the save rule says.
    /// Awaits `between` before each row.
    ///
    /// A refresh of the user root reaches its image (`UserRootFolder` is the
    /// root clients refresh, and its children are the libraries); a refresh
    /// of the `AggregateFolder` reaches the aggregate's and then the user
    /// root's (the scanner's `touched_passes`, which also refreshes the
    /// playlists in the aggregate's virtual `PlaylistsFolder`). Library
    /// validation opens with both, the `AggregateFolder` and then the user
    /// root, with default options whatever the scan's
    /// (`ValidateTopLibraryFolders`: `RootFolder.RefreshMetadata`, then
    /// `GetUserRootFolder().RefreshMetadata()`).
    ///
    /// TODO(parity, open work item — NOT an accepted divergence; gl-1847):
    /// every root's plan is taken with `locations_changed` false, where
    /// upstream's `AggregateFolder.RequiresRefresh` also fires when its
    /// physical locations (every library's) differ from the stored list. Fix
    /// path: pass the comparison for the `AggregateFolder` row, against the
    /// `PhysicalLocationsList` the previous scan stored (gl-1930,
    /// `LibraryScanner::record_root_locations`, which runs after this pass).
    ///
    /// # Errors
    ///
    /// Only when a root's row cannot be read or the refresh dates cannot be
    /// stamped; a failure drawing an image is logged.
    pub async fn refresh_roots_between<'b>(
        &self,
        kinds: &[BaseItemKind],
        options: &MetadataRefreshOptions,
        between: &'b (dyn Fn() -> BetweenFuture<'b> + Send + Sync),
    ) -> Result<DynamicImageReport, ServiceError> {
        let mut report = DynamicImageReport::default();
        if !self.processor.supports_image_collage_creation() {
            return Ok(report);
        }
        let request = RefreshRequest {
            options,
            force_save: false,
        };
        let mut rows = Vec::new();
        for &kind in kinds {
            rows.extend(self.items.get_item_list(&kind_query(kind)).await?);
        }
        let mut refreshed = Vec::new();
        for row in rows {
            between().await;
            // No library: `GetLibraryOptions` gives a root the defaults.
            let plan = crate::library_scan::unwalked_refresh_plan(Some(&row), options, None, false);
            let pass = self
                .refresh_tallied(&row, plan.run_all_providers, &mut report)
                .await;
            let decision = crate::refresh_plan::decide_save(plan, &request, pass);
            if decision.save
                && decision.stamp_refreshed
                && let Ok(id) = Uuid::parse_str(&row.id)
            {
                refreshed.push(id);
            }
        }
        if !refreshed.is_empty() {
            self.persistence
                .stamp_date_last_refreshed(&refreshed, chrono::Utc::now())
                .await?;
        }
        Ok(report)
    }

    /// Every row of `kinds` but those in `skip`, in that order, each behind
    /// its gate. A kind's ids are listed whole and its rows read a window at
    /// a time: a home-video or photo library makes a `Folder` or `PhotoAlbum`
    /// row of every directory (gl-1482).
    async fn refresh_kinds_between<'b>(
        &self,
        kinds: &[BaseItemKind],
        skip: &std::collections::HashSet<Uuid>,
        between: &'b (dyn Fn() -> BetweenFuture<'b> + Send + Sync),
    ) -> Result<DynamicImageReport, ServiceError> {
        let mut report = DynamicImageReport::default();
        if !self.processor.supports_image_collage_creation() {
            return Ok(report);
        }
        for &kind in kinds {
            // The row list's statement and plan, selecting only the id, so
            // the order is unchanged, ties included
            // (`ids_list_kinds_in_the_row_order` pins it).
            let rows: Vec<(Uuid, bool)> = self
                .items
                .get_item_ids(&kind_query(kind))
                .await?
                .into_iter()
                .filter(|id| !skip.contains(id))
                .map(|id| (id, false))
                .collect();
            self.refresh_windows(&rows, between, &mut report).await?;
        }
        Ok(report)
    }

    /// The Primaries of the rows an item refresh reached, each forced as that
    /// refresh was (`runAllProviders`) or else gated: the folders, photo
    /// albums and playlists a scan refreshed, drawn in its closing passes.
    ///
    /// Rows are drawn in the order given — a parent folder before the folder
    /// it copies from, as upstream refreshes a folder before its children — an
    /// id listed twice once (forced, and its stamp owed, if either listing
    /// was). Awaits `between` before each row; an id with no row, and a locked
    /// row, are skipped.
    ///
    /// The draw is the last of each row's providers, so the tail of its
    /// `RefreshMetadata` is written here (`MetadataService.cs:216-262`): the
    /// `DateLastRefreshed` stamp the rest of its refresh left to the draw,
    /// unless the draw failed (`RunCustomProvider` counts it a failure), and
    /// the repository save of a drawn image (`SaveInternal`'s `updateType >
    /// None`, [`touch_item_updated`](ItemPersistenceService::touch_item_updated)).
    /// Returns the rows drawn too, whose metadata savers the caller runs
    /// (`SaveItemAsync`'s `SaveMetadataAsync` with `ImageUpdate`).
    ///
    /// # Errors
    ///
    /// Only when the rows cannot be read. A failure drawing one row, or
    /// writing its stamp or save, is logged, leaves it unstamped, and the pass
    /// goes on.
    pub async fn refresh_rows_between<'b>(
        &self,
        rows: &[RefreshedRow],
        between: &'b (dyn Fn() -> BetweenFuture<'b> + Send + Sync),
    ) -> Result<(DynamicImageReport, Vec<Uuid>), ServiceError> {
        let mut report = DynamicImageReport::default();
        let mut order: Vec<RefreshedRow> = Vec::with_capacity(rows.len());
        let mut at: std::collections::HashMap<Uuid, usize> =
            std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            match at.entry(row.id) {
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let first = &mut order[*slot.get()];
                    first.force |= row.force;
                    first.stamp |= row.stamp;
                    first.saved |= row.saved;
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(order.len());
                    order.push(*row);
                }
            }
        }
        // Without a collage-capable encoder nothing is drawn, which is no
        // failure: the stamps are still owed.
        let outcomes: std::collections::HashMap<Uuid, PassOutcome> =
            if self.processor.supports_image_collage_creation() {
                let forced: Vec<(Uuid, bool)> =
                    order.iter().map(|row| (row.id, row.force)).collect();
                self.refresh_windows(&forced, between, &mut report)
                    .await?
                    .into_iter()
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
        let mut drawn = Vec::new();
        for row in &order {
            let pass = outcomes.get(&row.id).copied().unwrap_or_default();
            if pass.failed {
                continue;
            }
            // Unsaved, the rest of its refresh wrote no row, so the stamp
            // waits for a save the draw makes.
            if row.stamp
                && (row.saved || pass.changed)
                && let Err(err) = self
                    .persistence
                    .set_date_last_refreshed(row.id, Some(chrono::Utc::now()))
                    .await
            {
                tracing::warn!(%err, item_id = %row.id, "failed to record the item's refresh");
                continue;
            }
            if pass.changed {
                if let Err(err) = self.persistence.touch_item_updated(row.id).await {
                    tracing::warn!(%err, item_id = %row.id, "failed to save the item's drawn image");
                    continue;
                }
                drawn.push(row.id);
            }
        }
        Ok((report, drawn))
    }

    /// `rows` in order, each behind its gate and forced as listed, tallied
    /// into `report`. Whole rows are read a bind-sized window at a time, so a
    /// pass holds one window however many rows it draws; an id with no row
    /// is skipped. The window's image rows are read with it, and a row they
    /// settle ([`is_settled`](Self::is_settled)) costs no read of its own: a
    /// rescan of a music library reads no album's images one at a time
    /// (gl-1277). Returns what each row it drew changed or failed at; a row
    /// left out of it changed nothing.
    async fn refresh_windows<'b>(
        &self,
        rows: &[(Uuid, bool)],
        between: &'b (dyn Fn() -> BetweenFuture<'b> + Send + Sync),
        report: &mut DynamicImageReport,
    ) -> Result<Vec<(Uuid, PassOutcome)>, ServiceError> {
        let mut outcomes = Vec::new();
        for chunk in rows.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let ids: Vec<Uuid> = chunk.iter().map(|&(id, _)| id).collect();
            let mut found: std::collections::HashMap<Uuid, BaseItemEntity> = self
                .items
                .retrieve_items(&ids)
                .await?
                .into_iter()
                .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row)))
                .collect();
            let stored = self.items.get_image_infos_batch(&ids).await?;
            for &(id, force) in chunk {
                let Some(row) = found.remove(&id) else {
                    continue;
                };
                between().await;
                if !row.is_locked && self.is_settled(&row, id, stored.get(&id), force) {
                    report.examined += 1;
                    continue;
                }
                let pass = self.refresh_tallied(&row, force, report).await;
                if pass != PassOutcome::default() {
                    outcomes.push((id, pass));
                }
            }
        }
        Ok(outcomes)
    }

    /// One row of a pass, tallied into `report`; a failure is logged and the
    /// pass goes on — one unreadable poster must not lose every other image.
    /// A locked row is skipped: `RefreshWithProviders` returns before a locked
    /// item's custom providers (`MetadataService.cs:785-788`). Returns what
    /// the row's pass changed or failed at, for the save rule.
    async fn refresh_tallied(
        &self,
        row: &BaseItemEntity,
        force: bool,
        report: &mut DynamicImageReport,
    ) -> PassOutcome {
        if row.is_locked {
            return PassOutcome::default();
        }
        report.examined += 1;
        match self.refresh_item(row, force).await {
            Ok(ItemUpdateType::ImageUpdate) => {
                report.generated += 1;
                PassOutcome {
                    changed: true,
                    failed: false,
                }
            }
            Ok(_) => PassOutcome::default(),
            Err(err) => {
                tracing::warn!(%err, item_id = %row.id, kind = %row.type_, "dynamic image failed");
                PassOutcome {
                    changed: false,
                    failed: true,
                }
            }
        }
    }

    /// Port of `BaseDynamicImageProvider.FetchAsync` for one item: returns
    /// [`ItemUpdateType::ImageUpdate`] when a Primary was written, otherwise
    /// [`ItemUpdateType::None`].
    ///
    /// `force` is the metadata service's `runAllProviders` (a `FullRefresh` /
    /// `ReplaceAllMetadata` refresh): it skips the `HasChanged` date gate and
    /// resamples, but still never overwrites an image the provider did not
    /// create.
    ///
    /// # Errors
    ///
    /// A repository read/write failure, an unwritable art folder, or a collage
    /// the image processor could not composite.
    pub async fn refresh_item(
        &self,
        item: &BaseItemEntity,
        force: bool,
    ) -> Result<ItemUpdateType, ServiceError> {
        let Some(kind) = DynamicImageKind::for_entity(item) else {
            return Ok(ItemUpdateType::None);
        };
        let Ok(item_id) = Uuid::parse_str(&item.id) else {
            return Ok(ItemUpdateType::None);
        };
        if kind == DynamicImageKind::Folder && !self.folder_supported(item).await? {
            return Ok(ItemUpdateType::None);
        }
        let mut images = self.items.get_image_infos(item_id).await?;
        // `ValidateImages`, ahead of the providers: an image whose file is gone
        // is no image at all (an adopted database moved without its metadata
        // folder), so the provider draws a new one.
        if drop_missing_images(&mut images)
            && let Err(err) = self.persistence.save_item_images(item_id, &images).await
        {
            // The refresh goes on with the rows that are left; the draw's own
            // save writes them anyway.
            tracing::warn!(%err, item_id = %item_id, "failed to drop the item's missing images");
        }
        let item_dir = self.item_dir(item_id);
        // `SaveImage` names the file as `GetStandardSavePath` names a Primary
        // kept in the item's folder (`Path.ChangeExtension(…, ".png")` in
        // `CreateImage`): `poster.png`, `folder.<ext>` for an album.
        let stem =
            ferrofin_providers::local_images::internal_image_stem(&item.type_, ImageType::Primary);
        if let Some(primary) = images.iter().find(|i| i.image_type == ImageType::Primary)
            && self.primary_is_settled(kind, item_id, primary, force)
        {
            return Ok(ItemUpdateType::None);
        }

        let sources = self.sources_for(kind, item, item_id).await?;
        if sources.is_empty() {
            // `CreateImage` returns null for an empty set → `ItemUpdateType.None`.
            return Ok(ItemUpdateType::None);
        }

        off_runtime(|| std::fs::create_dir_all(&item_dir)).map_err(|e| {
            ServiceError::backend(format!(
                "failed to create the item art dir {}: {e}",
                item_dir.display()
            ))
        })?;
        let output = if matches!(
            kind,
            DynamicImageKind::PhotoAlbum | DynamicImageKind::MusicAlbum | DynamicImageKind::Folder
        ) {
            // One closure: the stale Primaries go before the copy lands.
            off_runtime(|| copy_single_image(&item_dir, &stem, &sources[0]))?
        } else {
            let output = item_dir.join(format!("{stem}.png"));
            let (width, height) = if kind == DynamicImageKind::UserView {
                THUMB_COLLAGE_SIZE
            } else {
                (SQUARE_COLLAGE_SIZE, SQUARE_COLLAGE_SIZE)
            };
            let options = ImageCollageOptions {
                input_paths: sources,
                output_path: output.to_string_lossy().into_owned(),
                width,
                height,
            };
            off_runtime(|| remove_other_primaries(&item_dir, &stem, &output));
            self.processor
                .create_image_collage(&options, item.name.as_deref())
                .await?;
            output
        };

        // `ProviderManager.SaveImage`: the new file replaces the Primary row
        // (other image types stay), recorded with the file's own modification
        // time so the next `HasChangedByDate` sees it as current.
        let mut info = ItemImageInfo {
            path: output.to_string_lossy().into_owned(),
            image_type: ImageType::Primary,
            date_modified: off_runtime(|| file_date_modified(&output)),
            width: 0,
            height: 0,
            blur_hash: None,
        };
        fill_image_metadata(
            self.processor.as_ref(),
            item_id,
            &output.to_string_lossy(),
            &mut info,
        )
        .await;
        let replaced = off_runtime(|| {
            replaced_primary(&self.metadata_dir.resolve(), item_id, &images, &output)
        });
        images.retain(|i| i.image_type != ImageType::Primary);
        images.insert(0, info);
        self.persistence.save_item_images(item_id, &images).await?;
        if let Some(file) = replaced {
            off_runtime(|| remove_replaced_file(item_id, &file));
        }
        tracing::debug!(item_id = %item.id, kind = ?kind, "dynamic image generated");
        Ok(ItemUpdateType::ImageUpdate)
    }

    /// Whether the item's stored `primary` leaves `kind`'s provider nothing to
    /// do: `FetchAsync` never replaces an image that is not the item's own,
    /// and `HasChanged` → `HasChangedByDate` redraws its own only when the
    /// file changed on disk (never a music album's), unless `force`.
    fn primary_is_settled(
        &self,
        kind: DynamicImageKind,
        item_id: Uuid,
        primary: &ItemImageInfo,
        force: bool,
    ) -> bool {
        !is_own_image(&self.metadata_dir.resolve(), item_id, primary)
            || (!force && (kind == DynamicImageKind::MusicAlbum || !has_changed_by_date(primary)))
    }

    /// Whether `row` needs no refresh by its `stored` images, read for its
    /// whole window before the pass reached it: every local file is still
    /// there, so `ValidateImages` drops none, and its Primary is settled
    /// ([`primary_is_settled`](Self::primary_is_settled)). A row this cannot
    /// settle is refreshed, which reads its images afresh, so one a lane
    /// refresh changed since the window's read is never drawn from stale rows.
    fn is_settled(
        &self,
        row: &BaseItemEntity,
        item_id: Uuid,
        stored: Option<&Vec<ItemImageInfo>>,
        force: bool,
    ) -> bool {
        let (Some(kind), Some(images)) = (DynamicImageKind::for_entity(row), stored) else {
            return false;
        };
        let Some(primary) = images.iter().find(|i| i.image_type == ImageType::Primary) else {
            return false;
        };
        off_runtime(|| {
            images
                .iter()
                .all(|image| !image.is_local_file() || Path::new(&image.path).is_file())
        }) && self.primary_is_settled(kind, item_id, primary, force)
    }

    /// `FolderImageProvider.Supports` for a row [`DynamicImageKind::for_entity`]
    /// already classified as a generic folder (`FolderImageProvider.cs:21-33`):
    /// false for a top parent.
    ///
    /// The parent row is read only for a folder that could be one — a row with
    /// no `ParentId` (the two roots) is answered without a query.
    async fn folder_supported(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        let kind = kind_from_type_name(&item.type_);
        // The `IHasCollectionType` value `BaseItem.IsTopParent` tests for `livetv`.
        let collection_type = kind
            .and_then(|kind| crate::dto_service::collection_type_of(item, kind))
            .map(CollectionType::json_name);
        if let Some(kind) = kind
            && crate::kinds::is_top_parent(kind, None, collection_type.as_deref())
        {
            return Ok(false);
        }
        let Some(parent) = item
            .parent_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok())
            .filter(|p| !p.is_nil())
        else {
            return Ok(true);
        };
        let parent_kind = self
            .items
            .retrieve_item(parent)
            .await?
            .and_then(|row| kind_from_type_name(&row.type_));
        Ok(!crate::kinds::is_top_parent(
            kind.unwrap_or(BaseItemKind::Folder),
            parent_kind,
            collection_type.as_deref(),
        ))
    }

    /// The item's art folder ([`own_art_dir`]).
    fn item_dir(&self, item_id: Uuid) -> PathBuf {
        own_art_dir(&self.metadata_dir.resolve(), item_id)
    }

    /// `GetItemsWithImages` + `GetStripCollageImagePaths` for one provider: the
    /// local image file paths the collage is built from, in source order.
    async fn sources_for(
        &self,
        kind: DynamicImageKind,
        item: &BaseItemEntity,
        item_id: Uuid,
    ) -> Result<Vec<String>, ServiceError> {
        match kind {
            DynamicImageKind::Genre => {
                self.genre_sources(item, &[BaseItemKind::Series, BaseItemKind::Movie])
                    .await
            }
            DynamicImageKind::MusicGenre => {
                self.genre_sources(
                    item,
                    &[
                        BaseItemKind::MusicAlbum,
                        BaseItemKind::MusicVideo,
                        BaseItemKind::Audio,
                    ],
                )
                .await
            }
            DynamicImageKind::Playlist => self.playlist_sources(item_id).await,
            DynamicImageKind::PhotoAlbum | DynamicImageKind::Folder => {
                self.folder_sources(item_id, false).await
            }
            DynamicImageKind::MusicAlbum => self.folder_sources(item_id, true).await,
            DynamicImageKind::MusicArtist => Ok(ArtistSources::image_paths()),
            DynamicImageKind::UserView => self.user_view_sources(item, item_id).await,
        }
    }

    /// `DynamicImageProvider.GetItemsWithImages` + `GetStripCollageImagePaths`
    /// for a movies, TV shows or playlists view: the view's items for its
    /// `UserId` with a Primary or a Thumb, shuffled, each drawn from its local
    /// Backdrop, else Primary, else Thumb. The items are a movies view's movies
    /// (`UserViewBuilder.GetMovieFolders`) and a TV shows view's series
    /// (`GetTvView` lists series, seasons and episodes, and each season and
    /// episode stands for its series), recursive with `CollapseBoxSetItems =
    /// false`, and every playlist the user sees for the Playlists view
    /// (`PlaylistsFolder.GetItemsInternal`, scoped by `AddUserToQuery`).
    ///
    /// The thumb collage draws one image, the first path `GetNextValidImage`
    /// decodes, so not every item's images are read: the ids come in random
    /// order, a window of them ([`ferrofin_db::BATCH_BIND_CHUNK`]) has its
    /// images read in one statement, and the window's paths go to the collage,
    /// which skips a file that is missing or does not decode. A later window
    /// is read only when one holds no local image; upstream would also reach
    /// it when every file of a window fails to decode.
    ///
    /// A view with no user (a shadow view) gets none, as upstream's query
    /// throws in `SetUser` for it. A season or episode the user sees under a
    /// series they cannot is never drawn, where upstream draws that hidden
    /// series: a Jellyfin bug not ported.
    ///
    /// TODO(parity, open work item — NOT an accepted divergence; gl-2007): a TV
    /// shows view samples its series alone, so a season or episode with no
    /// series, which upstream draws itself, is never drawn. Un-defer path: a
    /// repository filter for a view's seasons and episodes that have no series,
    /// sampled with the series as one shuffled set.
    async fn user_view_sources(
        &self,
        view: &BaseItemEntity,
        view_id: Uuid,
    ) -> Result<Vec<String>, ServiceError> {
        let data = crate::item_data::parse_data(view.data.as_deref());
        let user_id = crate::item_data::read_data_string(&data, "UserId")
            .and_then(|id| Uuid::parse_str(&id).ok())
            .filter(|id| !id.is_nil());
        let (Some(users), Some(user_id)) = (&self.users, user_id) else {
            return Ok(Vec::new());
        };
        let Some(user) = users.get_user_by_id(user_id).await? else {
            return Ok(Vec::new());
        };
        let mut query = InternalItemsQuery {
            user: Some(Arc::new(user)),
            recursive: true,
            collapse_box_set_items: Some(false),
            image_types: vec![ImageType::Primary, ImageType::Thumb],
            order_by: vec![(ItemSortBy::Random, SortOrder::Ascending)],
            ..InternalItemsQuery::default()
        };
        match crate::user_view_repository::view_type_of(view.data.as_deref()).as_deref() {
            // Unscoped: `AddUserToQuery` spans the user's views.
            Some("playlists") => query.include_item_types = vec![BaseItemKind::Playlist],
            Some("movies") => {
                query.parent_id = view_id;
                query.include_item_types = vec![BaseItemKind::Movie];
            }
            Some("tvshows") => {
                query.parent_id = view_id;
                query.include_item_types = vec![BaseItemKind::Series];
            }
            _ => return Ok(Vec::new()),
        }
        let ids = self.items.get_item_ids(&query).await?;
        for window in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            // No Live TV channel or programme is a movie, series or playlist,
            // so the stored rows need no `local_images` rule.
            let mut stored = self.items.get_image_infos_batch(window).await?;
            let paths: Vec<String> = window
                .iter()
                .filter_map(|id| strip_collage_path(&stored.remove(id)?, true))
                .collect();
            if !paths.is_empty() {
                return Ok(paths);
            }
        }
        Ok(Vec::new())
    }

    /// `GenreImageProvider` / `MusicGenreImageProvider.GetItemsWithImages`:
    /// `Genres = [name]`, `IncludeItemTypes = kinds`, `OrderBy Random`,
    /// `Limit = 4`, `Recursive`, `ImageTypes = [Primary]`.
    async fn genre_sources(
        &self,
        item: &BaseItemEntity,
        kinds: &[BaseItemKind],
    ) -> Result<Vec<String>, ServiceError> {
        let Some(name) = item.name.as_deref().filter(|n| !n.trim().is_empty()) else {
            return Ok(Vec::new());
        };
        let ids = self
            .items
            .get_item_ids(&InternalItemsQuery {
                genres: vec![name.to_owned()],
                include_item_types: kinds.to_vec(),
                order_by: vec![(ItemSortBy::Random, SortOrder::Ascending)],
                limit: Some(GENRE_COLLAGE_SOURCES),
                recursive: true,
                image_types: vec![ImageType::Primary],
                ..InternalItemsQuery::default()
            })
            .await?;
        self.strip_collage_paths(&ids).await
    }

    /// `PlaylistImageProvider.GetItemsWithImages`: for each member, an episode
    /// contributes its series (when that has a Primary), any item with a
    /// Primary contributes itself, and a song without one contributes its
    /// album; distinct by id, in playlist order.
    async fn playlist_sources(&self, playlist_id: Uuid) -> Result<Vec<String>, ServiceError> {
        let members = self
            .items
            .get_item_list(&InternalItemsQuery {
                parent_id: playlist_id,
                ..InternalItemsQuery::default()
            })
            .await?;
        let mut seen = std::collections::HashSet::new();
        let mut paths = Vec::new();
        for member in members {
            let Some(id) = self.playlist_member_source(&member).await? else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if let Some(path) = self.primary_or_thumb_path(id).await? {
                paths.push(path);
            }
            // Only four tiles fit a square collage: the first four distinct
            // sources are the whole output, so the walk stops there.
            if paths.len() >= SQUARE_COLLAGE_TILES {
                break;
            }
        }
        Ok(paths)
    }

    /// The item a playlist member contributes to the collage, if any.
    async fn playlist_member_source(
        &self,
        member: &BaseItemEntity,
    ) -> Result<Option<Uuid>, ServiceError> {
        let Ok(member_id) = Uuid::parse_str(&member.id) else {
            return Ok(None);
        };
        let member_kind = kind_from_type_name(&member.type_);
        if member_kind == Some(BaseItemKind::Episode)
            && let Some(series) = member
                .series_id
                .as_deref()
                .and_then(|s| Uuid::parse_str(s).ok())
            && self.has_primary(series).await?
        {
            return Ok(Some(series));
        }
        if self.has_primary(member_id).await? {
            return Ok(Some(member_id));
        }
        // `GetOwner() ?? GetParent()`, accepted only when it is a MusicAlbum.
        let parent = member
            .owner_id
            .as_deref()
            .or(member.parent_id.as_deref())
            .and_then(|s| Uuid::parse_str(s).ok());
        if let Some(parent_id) = parent
            && let Some(parent) = self.items.retrieve_item(parent_id).await?
            && kind_from_type_name(&parent.type_) == Some(BaseItemKind::MusicAlbum)
            && self.has_primary(parent_id).await?
        {
            return Ok(Some(parent_id));
        }
        Ok(None)
    }

    /// `BaseFolderImageProvider.GetItemsWithImages` (BaseFolderImageProvider.cs:29-44),
    /// shared by the music and photo album providers and `FolderImageProvider`:
    /// the folder's first descendant with a Primary — files before folders, then by
    /// sort name, `Limit = 1`. With `files_only`, `MusicAlbumImageProvider`'s:
    /// that row is dropped when it is a folder (an `IsFolder` filter in the
    /// query would steer it onto the `IsFolder` index, every file of the
    /// library, where the subtree drives it now).
    async fn folder_sources(
        &self,
        album_id: Uuid,
        files_only: bool,
    ) -> Result<Vec<String>, ServiceError> {
        let mut ids = self
            .items
            .get_item_ids(&folder_sources_query(album_id))
            .await?;
        if files_only && !ids.is_empty() {
            let files: std::collections::HashSet<Uuid> = self
                .items
                .retrieve_items(&ids)
                .await?
                .into_iter()
                .filter(|row| !row.is_folder)
                .filter_map(|row| Uuid::parse_str(&row.id).ok())
                .collect();
            ids.retain(|id| files.contains(id));
        }
        // `CreateSingleImage` takes the Primary only (no Thumb fallback) and
        // needs a file extension to carry over. A file that is gone (a
        // person's photo an NFO named, until their own refresh) is no source:
        // its copy would fail again on every scan.
        let mut paths = Vec::new();
        for id in ids {
            let infos = self.local_images(id).await?;
            if let Some(primary) = infos.iter().find(|i| i.image_type == ImageType::Primary)
                && Path::new(&primary.path).extension().is_some()
                && off_runtime(|| Path::new(&primary.path).is_file())
            {
                paths.push(primary.path.clone());
            }
        }
        Ok(paths)
    }

    /// `GetStripCollageImagePaths` over a sampled id list: each item's local
    /// Primary, else its local Thumb; items with neither drop out.
    async fn strip_collage_paths(&self, ids: &[Uuid]) -> Result<Vec<String>, ServiceError> {
        let mut paths = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(path) = self.primary_or_thumb_path(*id).await? {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    /// The item's local Primary path, else its local Thumb path.
    async fn primary_or_thumb_path(&self, id: Uuid) -> Result<Option<String>, ServiceError> {
        Ok(strip_collage_path(&self.local_images(id).await?, false))
    }

    /// The item's images a collage may draw: `IsLocalFile`, and for a Live TV
    /// item only those in the internal metadata directory, the parent of the
    /// item-art root ([`live_tv_image_is_internal`]). Upstream draws any local
    /// file a Live TV item's row names.
    async fn local_images(&self, id: Uuid) -> Result<Vec<ItemImageInfo>, ServiceError> {
        let served = self.items.get_image_infos_to_serve(id).await?;
        let art_root = self.metadata_dir.resolve();
        let mut images = Vec::with_capacity(served.images.len());
        for image in served.images {
            if !image.is_local_file() {
                continue;
            }
            if served.live_tv {
                let internal = match art_root.parent() {
                    Some(root) => live_tv_image_is_internal(&image.path, root).await,
                    None => false,
                };
                if !internal {
                    continue;
                }
            }
            images.push(image);
        }
        Ok(images)
    }

    /// `HasImage(ImageType.Primary)`.
    async fn has_primary(&self, id: Uuid) -> Result<bool, ServiceError> {
        Ok(self
            .items
            .get_image_infos(id)
            .await?
            .iter()
            .any(|i| i.image_type == ImageType::Primary))
    }
}

/// `GetStripCollageImagePaths` for one item's `images`: its first Backdrop
/// when `backdrop_first` (a `UserView`'s collage), else its first Primary,
/// else its first Thumb, each only while it is a local file.
fn strip_collage_path(images: &[ItemImageInfo], backdrop_first: bool) -> Option<String> {
    let pick = |kind: ImageType| {
        images
            .iter()
            .find(|i| i.image_type == kind)
            .filter(|i| i.is_local_file())
            .map(|i| i.path.clone())
    };
    backdrop_first
        .then(|| pick(ImageType::Backdrop))
        .flatten()
        .or_else(|| pick(ImageType::Primary))
        .or_else(|| pick(ImageType::Thumb))
}

/// Every row of `kind`, for a dynamic image pass.
fn kind_query(kind: BaseItemKind) -> InternalItemsQuery {
    InternalItemsQuery {
        include_item_types: vec![kind],
        ..InternalItemsQuery::default()
    }
}

/// The query of `BaseFolderImageProvider.GetItemsWithImages`
/// (BaseFolderImageProvider.cs:29-44): the folder's descendants with a
/// Primary, files before folders, then by sort name, `Limit = 1`. Driven by
/// the folder's subtree: every library validation runs it for each folder and
/// photo album it draws or re-checks.
fn folder_sources_query(folder_id: Uuid) -> InternalItemsQuery {
    InternalItemsQuery {
        parent_id: folder_id,
        recursive: true,
        drive_from_parent_subtree: true,
        image_types: vec![ImageType::Primary],
        order_by: vec![
            (ItemSortBy::IsFolder, SortOrder::Ascending),
            (ItemSortBy::SortName, SortOrder::Ascending),
        ],
        limit: Some(1),
        ..InternalItemsQuery::default()
    }
}

pub(crate) use ferrofin_providers::image_metadata::fill_image_metadata;

/// `BaseDynamicImageProvider.HasChangedByDate`: the recorded `DateModified`
/// differs from the file's current modification time. A file that can no
/// longer be read counts as changed (the image is gone; regenerate).
///
/// Both sides are compared at the database's 100 ns tick precision — the
/// stored value was truncated to it on the way in, so a raw nanosecond `mtime`
/// would never compare equal and every scan would redraw every collage.
fn has_changed_by_date(image: &ItemImageInfo) -> bool {
    let Ok(meta) = off_runtime(|| std::fs::metadata(&image.path)) else {
        return true;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    datetime_to_db(DateTime::<Utc>::from(modified)) != datetime_to_db(image.date_modified)
}

pub(crate) use ferrofin_providers::local_images::{
    earlier_art_dir, internal_metadata_dirs, legacy_art_dir, own_art_dir,
};

/// Whether `image` is the item's own (`BaseDynamicImageProvider.FetchAsync` /
/// `HasChanged`): a local file inside one of its
/// [`internal_metadata_dirs`] (`FileSystem.ContainsSubPath`).
#[must_use]
pub(crate) fn is_own_image(root: &Path, item_id: Uuid, image: &ItemImageInfo) -> bool {
    image.is_local_file()
        && internal_metadata_dirs(root, item_id)
            .iter()
            .any(|dir| Path::new(&image.path).starts_with(dir))
}

/// `ImageService.ValidateImages`: drops the local images whose file is gone,
/// returning whether any was.
pub(crate) fn drop_missing_images(images: &mut Vec<ItemImageInfo>) -> bool {
    if !images.iter().any(ItemImageInfo::is_local_file) {
        return false;
    }
    let before = images.len();
    off_runtime(|| {
        images.retain(|image| !image.is_local_file() || Path::new(&image.path).is_file());
    });
    images.len() != before
}

pub(crate) use ferrofin_providers::local_images::file_date_modified;

/// `BaseDynamicImageProvider.CreateSingleImage`: copies the source into the
/// item's folder as `<stem>.<source extension>`, replacing any earlier Primary.
fn copy_single_image(item_dir: &Path, stem: &str, source: &str) -> Result<PathBuf, ServiceError> {
    let source = Path::new(source);
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| ServiceError::invalid_input("single-image source has no extension"))?;
    let output = item_dir.join(format!("{stem}.{ext}"));
    remove_other_primaries(item_dir, stem, &output);
    std::fs::copy(source, &output).map_err(|e| {
        ServiceError::backend(format!(
            "failed to copy {} to {}: {e}",
            source.display(),
            output.display()
        ))
    })?;
    Ok(output)
}

/// Removes every `<stem>.<ext>` in `item_dir` other than `keep`, so a
/// regeneration under a different extension leaves one Primary file behind
/// (the rescan re-adopts files by stem and would otherwise find two).
fn remove_other_primaries(item_dir: &Path, stem: &str, keep: &Path) {
    for ext in ART_FILE_EXTENSIONS {
        let candidate = item_dir.join(format!("{stem}.{ext}"));
        if candidate != keep
            && candidate.exists()
            && let Err(err) = std::fs::remove_file(&candidate)
        {
            tracing::debug!(%err, path = %candidate.display(), "stale primary not removed");
        }
    }
}

/// `ImageSaver.SaveImage`'s "Delete the current path" once `output` is the
/// item's new Primary: the file of the Primary `images` stored until now, such
/// as one an earlier build drew in the item's `{ID}` folder. It is named only
/// when it lies in one of the item's own folders ([`is_own_image`]), with its
/// links resolved too, is not `output` (ignoring case, as upstream compares
/// paths), and no other of the item's rows names it. The caller removes it
/// once the new row is saved ([`remove_replaced_file`]), so no stored row
/// names a deleted file.
pub(crate) fn replaced_primary(
    root: &Path,
    item_id: Uuid,
    images: &[ItemImageInfo],
    output: &Path,
) -> Option<PathBuf> {
    use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
    let previous = images.iter().find(|i| i.image_type == ImageType::Primary)?;
    if equals_ordinal_ignore_case(&previous.path, &output.to_string_lossy())
        || !is_own_image(root, item_id, previous)
        || images
            .iter()
            .filter(|i| equals_ordinal_ignore_case(&i.path, &previous.path))
            .count()
            > 1
    {
        return None;
    }
    let file = Path::new(&previous.path);
    let parent = file.parent()?.canonicalize().ok()?;
    internal_metadata_dirs(root, item_id)
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .any(|dir| parent.starts_with(dir))
        .then(|| file.to_owned())
}

/// Deletes the replaced Primary [`replaced_primary`] named; one already gone
/// is no failure, and one that cannot go stays, logged.
pub(crate) fn remove_replaced_file(item_id: Uuid, file: &Path) {
    if let Err(err) = std::fs::remove_file(file)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(%err, %item_id, path = %file.display(), "replaced primary not removed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_persistence_service::FerrofinItemPersistenceService;
    use crate::item_type_lookup::stored_type_name;
    use crate::test_support::{image_info, item_repository_over, seed_images, test_db};
    use ferrofin_db::Database;
    use ferrofin_db::enums::ItemValueType;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_drawing::image_encoder::ImageCrateEncoder;
    use ferrofin_drawing::processor::ImageProcessor as DrawingProcessor;
    use ferrofin_traits::persistence::LinkedChildrenService;
    use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};

    /// A row an item refresh reached that owes the draw no stamp.
    fn drawn(id: Uuid, force: bool) -> RefreshedRow {
        RefreshedRow {
            id,
            force,
            stamp: false,
            saved: false,
        }
    }

    /// Writes a small solid-colour PNG and returns its path.
    fn write_png(dir: &Path, name: &str, rgb: [u8; 3]) -> String {
        let mut img = image::RgbImage::new(24, 36);
        for px in img.pixels_mut() {
            *px = image::Rgb(rgb);
        }
        let path = dir.join(name);
        img.save(&path).expect("write png");
        path.to_string_lossy().into_owned()
    }

    struct Fixture {
        db: Database,
        tmp: tempfile::TempDir,
        providers: DynamicImageProviders,
        items: Arc<dyn ItemRepository>,
        persistence: Arc<FerrofinItemPersistenceService>,
    }

    async fn fixture() -> Fixture {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let items = item_repository_over(db.clone());
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let processor: Arc<dyn ImageProcessor> = Arc::new(DrawingProcessor::new(
            Arc::new(ImageCrateEncoder::new()),
            tmp.path().join("cache"),
        ));
        let providers = DynamicImageProviders::new(
            Arc::clone(&items),
            persistence.clone(),
            processor,
            tmp.path().join("metadata").join("library"),
        );
        Fixture {
            db,
            tmp,
            providers,
            items,
            persistence,
        }
    }

    impl Fixture {
        fn media_dir(&self) -> PathBuf {
            let dir = self.tmp.path().join("media");
            std::fs::create_dir_all(&dir).expect("media dir");
            dir
        }

        /// Seeds a row of `kind`, tagged with `genre` (materializing the
        /// by-name Genre row), with an optional poster as its Primary.
        async fn seed(
            &self,
            kind: BaseItemKind,
            name: &str,
            genre: Option<&str>,
            poster: Option<&str>,
        ) -> Uuid {
            let id = Uuid::new_v4();
            self.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(id),
                    type_: stored_type_name(kind).expect("type name").to_owned(),
                    name: Some(name.to_owned()),
                    ..Default::default()
                }])
                .await
                .expect("seed item");
            if let Some(genre) = genre {
                self.persistence
                    .save_item_values(id, &[(i32::from(ItemValueType::Genre), genre.to_owned())])
                    .await
                    .expect("genre");
            }
            if let Some(poster) = poster {
                seed_images(
                    &self.db,
                    id,
                    &[image_info(ImageType::Primary, poster, None)],
                )
                .await;
            }
            id
        }

        async fn by_name(&self, kind: BaseItemKind, name: &str) -> BaseItemEntity {
            self.by_name_opt(kind, name)
                .await
                .expect("by-name row exists")
        }

        async fn by_name_opt(&self, kind: BaseItemKind, name: &str) -> Option<BaseItemEntity> {
            self.items
                .get_item_list(&InternalItemsQuery {
                    include_item_types: vec![kind],
                    name: Some(name.to_owned()),
                    ..InternalItemsQuery::default()
                })
                .await
                .expect("query")
                .into_iter()
                .next()
        }

        async fn primary_of(&self, id: Uuid) -> Option<ItemImageInfo> {
            self.items
                .get_image_infos(id)
                .await
                .expect("images")
                .into_iter()
                .find(|i| i.image_type == ImageType::Primary)
        }
    }

    /// `DynamicImageProvider.Supports` (`IsUsingCollectionStrip`): a movies, TV
    /// shows or playlists view, its `ViewType` bound by name or by number; no
    /// other view.
    #[test]
    fn only_a_movies_tv_or_playlists_view_has_the_view_provider() {
        let view = |data: &str| BaseItemEntity {
            type_: stored_type_name(BaseItemKind::UserView)
                .expect("type name")
                .to_owned(),
            data: Some(data.to_owned()),
            ..Default::default()
        };
        for (data, supported) in [
            (r#"{"ViewType":"movies"}"#, true),
            (r#"{"ViewType":"tvshows"}"#, true),
            (r#"{"ViewType":"playlists"}"#, true),
            (r#"{"ViewType":11}"#, true),
            (r#"{"ViewType":"folders"}"#, false),
            (r#"{"ViewType":"livetv"}"#, false),
            (r#"{"ViewType":"music"}"#, false),
            (r#"{"ViewType":"boxsets"}"#, false),
            ("{}", false),
        ] {
            assert_eq!(
                DynamicImageKind::for_entity(&view(data)),
                supported.then_some(DynamicImageKind::UserView),
                "{data}"
            );
        }
    }

    /// A view is drawn as its `UserId` sees it, so a shadow view, which has
    /// none, gets no image (upstream's query throws in `SetUser`), where the
    /// same view of the same library for a user gets a 960×540 thumb collage.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_view_without_a_user_gets_no_collage() {
        let mut fx = fixture().await;
        fx.providers.users = Some(Arc::new(crate::user_manager::FerrofinUserManager::new(
            fx.db.clone(),
        )));
        let user = Uuid::new_v4();
        crate::test_support::seed_user_with_defaults(&fx.db, user).await;
        let (library, movie) = (Uuid::new_v4(), Uuid::new_v4());
        crate::test_support::seed_named_item(
            &fx.db,
            library,
            BaseItemKind::CollectionFolder,
            "Films",
        )
        .await;
        crate::test_support::seed_top_parented_item(
            &fx.db,
            movie,
            BaseItemKind::Movie,
            "Heat",
            library,
        )
        .await;
        let poster = write_png(&fx.media_dir(), "heat.png", [9, 9, 9]);
        seed_images(
            &fx.db,
            movie,
            &[image_info(ImageType::Primary, &poster, None)],
        )
        .await;
        let view = |data: serde_json::Value| BaseItemEntity {
            id: guid_to_db(Uuid::new_v4()),
            type_: stored_type_name(BaseItemKind::UserView)
                .expect("type name")
                .to_owned(),
            name: Some("Films".to_owned()),
            data: Some(data.to_string()),
            ..Default::default()
        };
        let shadow = view(serde_json::json!({"ViewType": "movies", "DisplayParentId": library}));
        let users = view(serde_json::json!({
            "ViewType": "movies",
            "DisplayParentId": library,
            "UserId": user,
        }));
        fx.persistence
            .save_items(&[shadow.clone(), users.clone()])
            .await
            .expect("views");

        assert_eq!(
            fx.providers
                .refresh_item(&shadow, true)
                .await
                .expect("shadow"),
            ItemUpdateType::None
        );
        assert_eq!(
            fx.providers
                .refresh_item(&users, true)
                .await
                .expect("user's"),
            ItemUpdateType::ImageUpdate
        );
        let id = |row: &BaseItemEntity| Uuid::parse_str(&row.id).expect("id");
        assert!(fx.primary_of(id(&shadow)).await.is_none());
        let primary = fx.primary_of(id(&users)).await.expect("drawn");
        assert_eq!((primary.width, primary.height), (960, 540));
    }

    /// `DynamicImageProvider.GetItemsWithImages` for a user's movies view: only
    /// a movie the view lists that has a Primary or a Thumb is a source, so a
    /// view whose movies have only a Backdrop, or whose only poster is in
    /// another library, gets nothing. Among the sources, a file that is gone or
    /// does not decode is passed over (`GetNextValidImage`), and the collage is
    /// the next one's Backdrop, darkened by the strip's shadow.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_view_draws_the_next_decodable_image_of_a_movie_it_lists() {
        let mut fx = fixture().await;
        fx.providers.users = Some(Arc::new(crate::user_manager::FerrofinUserManager::new(
            fx.db.clone(),
        )));
        let user = Uuid::new_v4();
        crate::test_support::seed_user_with_defaults(&fx.db, user).await;
        let (films, other) = (Uuid::new_v4(), Uuid::new_v4());
        let media = fx.media_dir();
        let movie = |library: Uuid, images: Vec<ItemImageInfo>| {
            let db = fx.db.clone();
            async move {
                let id = Uuid::new_v4();
                crate::test_support::seed_top_parented_item(
                    &db,
                    id,
                    BaseItemKind::Movie,
                    "Movie",
                    library,
                )
                .await;
                seed_images(&db, id, &images).await;
            }
        };
        for library in [films, other] {
            crate::test_support::seed_named_item(
                &fx.db,
                library,
                BaseItemKind::CollectionFolder,
                "Library",
            )
            .await;
        }
        let red = write_png(&media, "red.png", [200, 0, 0]);
        let green = write_png(&media, "green.png", [0, 200, 0]);
        movie(films, vec![image_info(ImageType::Backdrop, &green, None)]).await;
        movie(other, vec![image_info(ImageType::Primary, &green, None)]).await;
        let view = BaseItemEntity {
            id: guid_to_db(Uuid::new_v4()),
            type_: stored_type_name(BaseItemKind::UserView)
                .expect("type name")
                .to_owned(),
            data: Some(
                serde_json::json!({"ViewType": "movies", "DisplayParentId": films, "UserId": user})
                    .to_string(),
            ),
            ..Default::default()
        };
        fx.persistence
            .save_items(std::slice::from_ref(&view))
            .await
            .expect("view");
        let refresh = || fx.providers.refresh_item(&view, true);

        assert_eq!(refresh().await.expect("refresh"), ItemUpdateType::None);

        let garbage = media.join("garbage.png");
        std::fs::write(&garbage, b"not an image").expect("garbage");
        let gone = media.join("gone.png");
        movie(
            films,
            vec![image_info(
                ImageType::Primary,
                &gone.to_string_lossy(),
                None,
            )],
        )
        .await;
        movie(
            films,
            vec![image_info(
                ImageType::Thumb,
                &garbage.to_string_lossy(),
                None,
            )],
        )
        .await;
        movie(
            films,
            vec![
                image_info(ImageType::Primary, &green, None),
                image_info(ImageType::Backdrop, &red, None),
            ],
        )
        .await;
        assert_eq!(
            refresh().await.expect("refresh"),
            ItemUpdateType::ImageUpdate
        );
        let primary = fx
            .primary_of(Uuid::parse_str(&view.id).expect("id"))
            .await
            .expect("drawn");
        let drawn = image::open(&primary.path).expect("decode").to_rgb8();
        assert_eq!(drawn.dimensions(), (960, 540));
        assert_eq!(drawn.get_pixel(480, 270).0, [106, 0, 0], "the red backdrop");
    }

    /// A genre with two movie posters gets a 600×600 Primary written into its
    /// metadata folder and registered on the row (`GET /Genres/{name}/Images/
    /// Primary` serves it from there).
    #[tokio::test(flavor = "multi_thread")]
    async fn genre_with_movie_posters_gets_a_square_collage() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let a = write_png(&media, "a-poster.png", [200, 20, 20]);
        let b = write_png(&media, "b-poster.png", [20, 20, 200]);
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), Some(&a))
            .await;
        fx.seed(BaseItemKind::Movie, "Ronin", Some("Crime"), Some(&b))
            .await;

        let report = fx.providers.refresh_all().await.expect("pass");
        assert_eq!(report.generated, 1, "{report:?}");

        let genre = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("genre id");
        let primary = fx.primary_of(genre_id).await.expect("genre has a Primary");
        assert_eq!(
            Path::new(&primary.path),
            own_art_dir(&fx.tmp.path().join("metadata/library"), genre_id).join("poster.png")
        );
        let decoded = image::open(&primary.path).expect("decodable png");
        assert_eq!((decoded.width(), decoded.height()), (600, 600));
        assert_eq!((primary.width, primary.height), (600, 600));
        assert!(primary.blur_hash.as_deref().is_some_and(|h| !h.is_empty()));
        // The tiles are the two posters, laid out 2×2: the top-left cell is
        // one poster's colour and the canvas is not blank.
        let rgb = decoded.to_rgb8();
        let tl = rgb.get_pixel(10, 10).0;
        assert!(tl == [200, 20, 20] || tl == [20, 20, 200], "{tl:?}");
    }

    /// A collage an earlier build drew into the item's `{ID}` folder as
    /// `primary.png` is the item's own: drawn again, the new one goes to
    /// Jellyfin's `{xx}/{idN}/poster.png` and the old file goes with its row
    /// (`ImageSaver.SaveImage`'s "Delete the current path").
    #[tokio::test(flavor = "multi_thread")]
    async fn a_collage_an_earlier_build_drew_moves_to_jellyfins_folder() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let a = write_png(&media, "a-poster.png", [200, 20, 20]);
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), Some(&a))
            .await;
        fx.providers.refresh_all().await.expect("first pass");
        let genre = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("genre id");
        let root = fx.tmp.path().join("metadata/library");
        let earlier = earlier_art_dir(&root, genre_id).join("primary.png");
        std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
        std::fs::write(&earlier, b"an earlier collage").unwrap();
        std::fs::remove_file(own_art_dir(&root, genre_id).join("poster.png")).unwrap();
        seed_images(
            &fx.db,
            genre_id,
            &[image_info(
                ImageType::Primary,
                &earlier.to_string_lossy(),
                None,
            )],
        )
        .await;

        let update = fx
            .providers
            .refresh_item(&genre, true)
            .await
            .expect("redraw");
        assert_eq!(update, ItemUpdateType::ImageUpdate);
        let primary = fx.primary_of(genre_id).await.expect("primary");
        assert_eq!(
            Path::new(&primary.path),
            own_art_dir(&root, genre_id).join("poster.png")
        );
        assert!(Path::new(&primary.path).is_file());
        assert!(!earlier.exists(), "the replaced collage is removed");
    }

    /// A second pass over a current image is a no-op: the recorded
    /// `DateModified` matches the file, so `HasChangedByDate` is false.
    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_generated_image_is_not_regenerated() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let a = write_png(&media, "a-poster.png", [200, 20, 20]);
        fx.seed(BaseItemKind::Series, "Lost", Some("Drama"), Some(&a))
            .await;
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let genre = fx.by_name(BaseItemKind::Genre, "Drama").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        let first = fx.primary_of(genre_id).await.expect("primary");
        let first_bytes = std::fs::read(&first.path).expect("read");

        let report = fx.providers.refresh_all().await.expect("pass");
        assert_eq!(report.generated, 0, "{report:?}");
        let again = fx.primary_of(genre_id).await.expect("primary");
        assert_eq!(again.date_modified, first.date_modified);
        assert_eq!(std::fs::read(&again.path).expect("read"), first_bytes);

        // A forced refresh (FullRefresh) redraws even a current image.
        let forced = fx
            .providers
            .refresh_item(&genre, true)
            .await
            .expect("forced");
        assert_eq!(forced, ItemUpdateType::ImageUpdate);
    }

    /// gl-576: the rows an item refresh reached redraw as that refresh ran —
    /// a forced one past the date gate, a gated one only when it opens — and
    /// an id with no row is skipped. The seam the provider manager calls is
    /// the same `FetchAsync`.
    #[tokio::test(flavor = "multi_thread")]
    async fn refreshed_rows_redraw_forced_or_gated() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let a = write_png(&media, "a-poster.png", [200, 20, 20]);
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), Some(&a))
            .await;
        fx.seed(BaseItemKind::Series, "Lost", Some("Drama"), Some(&a))
            .await;
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 2);
        let crime = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let drama = fx.by_name(BaseItemKind::Genre, "Drama").await;
        let id = |row: &BaseItemEntity| Uuid::parse_str(&row.id).expect("id");

        let nothing = || -> BetweenFuture<'_> { Box::pin(async {}) };
        let (report, _) = fx
            .providers
            .refresh_rows_between(
                &[
                    drawn(id(&crime), false),
                    drawn(id(&drama), false),
                    drawn(Uuid::new_v4(), true),
                    // Listed twice: drawn once, forced as either listing.
                    drawn(id(&crime), true),
                ],
                &nothing,
            )
            .await
            .expect("pass");
        assert_eq!(
            report,
            DynamicImageReport {
                examined: 2,
                generated: 1
            }
        );

        let seam: &dyn GeneratedImageProvider = &fx.providers;
        assert_eq!(
            seam.refresh_generated_image(&drama, true)
                .await
                .expect("forced"),
            ItemUpdateType::ImageUpdate
        );
        assert_eq!(
            seam.refresh_generated_image(&drama, false)
                .await
                .expect("gated"),
            ItemUpdateType::None
        );

        // The gated pass leaves out the rows a forced pass already drew.
        let report = fx
            .providers
            .refresh_all_between(&std::collections::HashSet::from([id(&crime)]), &nothing)
            .await
            .expect("pass");
        assert_eq!(report.examined, 1, "{report:?}");
    }

    /// gl-593: the draw is the last of a row's providers, so it writes the
    /// stamp the rest of the refresh left it: unless it fails, and for a row
    /// that refresh did not save only with the image it draws, whose save
    /// moves `DateLastSaved` and names the row for its metadata savers.
    #[tokio::test(flavor = "multi_thread")]
    async fn refreshed_rows_write_the_stamp_their_draw_owes() {
        use std::os::unix::fs::PermissionsExt as _;
        let fx = fixture().await;
        let a = write_png(&fx.media_dir(), "a-poster.png", [200, 20, 20]);
        let genres = ["Saved", "Unsaved", "Failed", "Drawn"];
        for genre in genres {
            fx.seed(BaseItemKind::Movie, genre, Some(genre), Some(&a))
                .await;
        }
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 4);
        let mut ids = Vec::new();
        for genre in genres {
            ids.push(
                Uuid::parse_str(&fx.by_name(BaseItemKind::Genre, genre).await.id).expect("id"),
            );
        }
        let [saved, unsaved, failed, redrawn] = ids[..] else {
            unreachable!("four genres")
        };
        let items = &fx.items;
        let row = |id| async move { items.retrieve_item(id).await.expect("read").expect("row") };
        let before = row(redrawn).await.date_last_saved;
        // The collage is written beside its old file: its folder read-only
        // fails the draw.
        let dir = PathBuf::from(fx.primary_of(failed).await.expect("primary").path)
            .parent()
            .expect("art dir")
            .to_owned();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        if std::fs::write(dir.join("probe"), b"").is_ok() {
            eprintln!("skipped: a read-only folder is writable here (running as root?)");
            return;
        }

        let owed = |id, force, saved| RefreshedRow {
            id,
            force,
            stamp: true,
            saved,
        };
        let nothing = || -> BetweenFuture<'_> { Box::pin(async {}) };
        let (_, drawn) = fx
            .providers
            .refresh_rows_between(
                &[
                    owed(saved, false, true),
                    owed(unsaved, false, false),
                    owed(failed, true, true),
                    owed(redrawn, true, false),
                ],
                &nothing,
            )
            .await
            .expect("pass");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        assert_eq!(drawn, [redrawn]);
        assert!(row(saved).await.date_last_refreshed.is_some(), "saved");
        assert_eq!(
            row(unsaved).await.date_last_refreshed,
            None,
            "nothing saved"
        );
        assert_eq!(
            row(failed).await.date_last_refreshed,
            None,
            "the draw failed"
        );
        let redrawn = row(redrawn).await;
        assert!(
            redrawn.date_last_refreshed.is_some(),
            "saved with its image"
        );
        assert!(redrawn.date_last_saved > before, "the image's save");
    }

    /// `HasChangedByDate`: a file modified out of band no longer matches the
    /// recorded `DateModified`, so the next pass regenerates it.
    #[tokio::test(flavor = "multi_thread")]
    async fn image_touched_on_disk_is_regenerated() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let a = write_png(&media, "a-poster.png", [200, 20, 20]);
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), Some(&a))
            .await;
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let genre = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        let primary = fx.primary_of(genre_id).await.expect("primary");

        // Rewrite the file a second into the future so the mtime differs.
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&primary.path)
            .expect("open")
            .set_modified(future)
            .expect("set mtime");
        assert!(has_changed_by_date(&primary));

        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let redrawn = fx.primary_of(genre_id).await.expect("primary");
        assert!(!has_changed_by_date(&redrawn));
    }

    /// No source carries an image → nothing is written and nothing is
    /// registered (`CreateImage` returns null → `ItemUpdateType.None`).
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_written_without_sources() {
        let fx = fixture().await;
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), None)
            .await;
        let report = fx.providers.refresh_all().await.expect("pass");
        assert_eq!(report.generated, 0);
        assert!(report.examined >= 1);
        let genre = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        assert!(fx.primary_of(genre_id).await.is_none());
        assert!(!own_art_dir(&fx.tmp.path().join("metadata/library"), genre_id).exists());
    }

    /// `MusicGenreImageProvider` samples the audio kinds: a genre carried only
    /// by songs/albums gets its collage from their covers — and the video
    /// provider (Series/Movie) finds nothing for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn music_genre_samples_audio_kinds() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let cover = write_png(&media, "cover.png", [10, 160, 10]);
        let album = fx
            .seed(
                BaseItemKind::MusicAlbum,
                "Kind of Blue",
                Some("Jazz"),
                Some(&cover),
            )
            .await;
        fx.seed(BaseItemKind::Audio, "So What", Some("Jazz"), Some(&cover))
            .await;
        // A music item's genre materializes ONLY as a `MusicGenre` row —
        // upstream keeps `Genre` and `MusicGenre` disjoint
        // (`LibraryManager.GetMusicGenre` vs `GetGenre`).
        assert!(
            fx.by_name_opt(BaseItemKind::Genre, "Jazz").await.is_none(),
            "a music genre must not also produce a plain Genre row"
        );
        let genre = fx.by_name(BaseItemKind::MusicGenre, "Jazz").await;

        let video = fx
            .providers
            .sources_for(DynamicImageKind::Genre, &genre, album)
            .await
            .expect("video sources");
        assert!(video.is_empty(), "{video:?}");
        let music = fx
            .providers
            .sources_for(DynamicImageKind::MusicGenre, &genre, album)
            .await
            .expect("music sources");
        assert_eq!(music.len(), 2);
        assert!(music.iter().all(|p| p == &cover));

        let report = fx.providers.refresh_all().await.expect("pass");
        // Exactly one by-name row carries "Jazz" — the `MusicGenre` row the
        // scanner materializes for a music item's genre — and it earns the
        // collage. `/MusicGenres` and a music library's Genres tab list it; an
        // unscoped or non-music Genres tab does not.
        assert_eq!(report.generated, 1);
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        let primary = fx.primary_of(genre_id).await.expect("music genre primary");
        let decoded = image::open(&primary.path).expect("png");
        assert_eq!((decoded.width(), decoded.height()), (600, 600));
        assert_eq!(decoded.to_rgb8().get_pixel(10, 10).0, [10, 160, 10]);
    }

    /// `GenreImageProvider` samples Series/Movie only: a `Genre` row whose
    /// videos have no art draws nothing, even when same-named music items
    /// carry covers — those belong to the `MusicGenre` row's collage.
    #[tokio::test(flavor = "multi_thread")]
    async fn genre_without_video_art_does_not_borrow_music_covers() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let cover = write_png(&media, "cover.png", [10, 160, 10]);
        fx.seed(BaseItemKind::Movie, "Whiplash", Some("Jazz"), None)
            .await;
        fx.seed(
            BaseItemKind::MusicAlbum,
            "Kind of Blue",
            Some("Jazz"),
            Some(&cover),
        )
        .await;

        let report = fx.providers.refresh_all().await.expect("pass");
        assert_eq!(report.generated, 1, "{report:?}");
        let genre = fx.by_name(BaseItemKind::Genre, "Jazz").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        assert!(fx.primary_of(genre_id).await.is_none());
        let music = fx.by_name(BaseItemKind::MusicGenre, "Jazz").await;
        let music_id = Uuid::parse_str(&music.id).expect("id");
        assert!(fx.primary_of(music_id).await.is_some());
    }

    /// The genre query honours `ImageTypes = [Primary]`: a movie without a
    /// poster is not a source, a movie whose only art is a Thumb is not
    /// sampled either (the filter is on Primary), and the sample is capped at 4.
    #[tokio::test(flavor = "multi_thread")]
    async fn genre_sampling_requires_a_primary_and_caps_at_four() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let poster = write_png(&media, "poster.png", [1, 2, 3]);
        for i in 0..6 {
            fx.seed(
                BaseItemKind::Movie,
                &format!("M{i}"),
                Some("Action"),
                Some(&poster),
            )
            .await;
        }
        fx.seed(BaseItemKind::Movie, "Bare", Some("Action"), None)
            .await;
        let thumb_only = fx
            .seed(BaseItemKind::Movie, "ThumbOnly", Some("Action"), None)
            .await;
        seed_images(
            &fx.db,
            thumb_only,
            &[image_info(ImageType::Thumb, &poster, None)],
        )
        .await;
        let genre = fx.by_name(BaseItemKind::Genre, "Action").await;
        let sources = fx
            .providers
            .sources_for(DynamicImageKind::Genre, &genre, thumb_only)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 4, "{sources:?}");
    }

    /// A Primary the provider did not create — a local file outside the item's
    /// metadata folder, or a remote URL — is never replaced.
    #[tokio::test(flavor = "multi_thread")]
    async fn foreign_primary_is_left_alone() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let poster = write_png(&media, "poster.png", [1, 2, 3]);
        let user_art = write_png(&media, "genre-folder.png", [9, 9, 9]);
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), Some(&poster))
            .await;
        let genre = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        seed_images(
            &fx.db,
            genre_id,
            &[image_info(ImageType::Primary, &user_art, None)],
        )
        .await;

        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 0);
        assert_eq!(fx.primary_of(genre_id).await.expect("kept").path, user_art);
        // Even forced.
        assert_eq!(
            fx.providers
                .refresh_item(&genre, true)
                .await
                .expect("forced"),
            ItemUpdateType::None
        );

        seed_images(
            &fx.db,
            genre_id,
            &[image_info(
                ImageType::Primary,
                "https://img.example/crime.png",
                None,
            )],
        )
        .await;
        assert_eq!(
            fx.providers
                .refresh_item(&genre, true)
                .await
                .expect("remote"),
            ItemUpdateType::None
        );
    }

    /// A regenerated Primary replaces only the Primary row — an uploaded
    /// Backdrop on the genre survives.
    #[tokio::test(flavor = "multi_thread")]
    async fn other_image_types_survive_generation() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let poster = write_png(&media, "poster.png", [1, 2, 3]);
        let backdrop = write_png(&media, "backdrop.png", [4, 5, 6]);
        fx.seed(BaseItemKind::Movie, "Heat", Some("Crime"), Some(&poster))
            .await;
        let genre = fx.by_name(BaseItemKind::Genre, "Crime").await;
        let genre_id = Uuid::parse_str(&genre.id).expect("id");
        seed_images(
            &fx.db,
            genre_id,
            &[image_info(ImageType::Backdrop, &backdrop, None)],
        )
        .await;

        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let images = fx.items.get_image_infos(genre_id).await.expect("images");
        assert_eq!(images.len(), 2);
        assert!(
            images
                .iter()
                .any(|i| i.image_type == ImageType::Backdrop && i.path == backdrop)
        );
        assert!(images.iter().any(|i| i.image_type == ImageType::Primary));
    }

    /// `PlaylistImageProvider`: members contribute themselves, an episode its
    /// series, a song its album; distinct by id.
    #[tokio::test(flavor = "multi_thread")]
    async fn playlist_sources_follow_episode_series_and_song_album() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let series_art = write_png(&media, "series.png", [1, 1, 1]);
        let album_art = write_png(&media, "album.png", [2, 2, 2]);
        let movie_art = write_png(&media, "movie.png", [3, 3, 3]);

        let series = fx
            .seed(BaseItemKind::Series, "Lost", None, Some(&series_art))
            .await;
        let album = fx
            .seed(
                BaseItemKind::MusicAlbum,
                "Kind of Blue",
                None,
                Some(&album_art),
            )
            .await;
        let movie = fx
            .seed(BaseItemKind::Movie, "Heat", None, Some(&movie_art))
            .await;
        let playlist = fx.seed(BaseItemKind::Playlist, "Mix", None, None).await;
        // Two episodes of the series (no art of their own) and two album tracks.
        let mut members = vec![movie];
        for n in 0..2 {
            let ep = Uuid::new_v4();
            fx.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(ep),
                    type_: stored_type_name(BaseItemKind::Episode).unwrap().to_owned(),
                    name: Some(format!("E{n}")),
                    series_id: Some(guid_to_db(series)),
                    ..Default::default()
                }])
                .await
                .expect("episode");
            members.push(ep);
            let track = Uuid::new_v4();
            fx.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(track),
                    type_: stored_type_name(BaseItemKind::Audio).unwrap().to_owned(),
                    name: Some(format!("T{n}")),
                    parent_id: Some(guid_to_db(album)),
                    ..Default::default()
                }])
                .await
                .expect("track");
            members.push(track);
        }
        // `upsert_linked_child` appends in call order (SortOrder = max + 1).
        let links =
            crate::linked_children_service::FerrofinLinkedChildrenService::new(fx.db.clone());
        for m in &members {
            links
                .upsert_linked_child(playlist, *m, 0)
                .await
                .expect("link");
        }

        let row = fx.items.retrieve_item(playlist).await.unwrap().unwrap();
        let mut sources = fx
            .providers
            .sources_for(DynamicImageKind::Playlist, &row, playlist)
            .await
            .expect("sources");
        sources.sort();
        let mut expected = vec![movie_art.clone(), series_art.clone(), album_art.clone()];
        expected.sort();
        assert_eq!(sources, expected);

        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let primary = fx.primary_of(playlist).await.expect("playlist primary");
        let decoded = image::open(&primary.path).expect("png");
        assert_eq!((decoded.width(), decoded.height()), (600, 600));
    }

    /// `IsTopParent`'s `livetv` test reads `IHasCollectionType.CollectionType`,
    /// never a stray `CollectionType` member on a plain folder, which is no
    /// `IHasCollectionType`. [`DynamicImageKind::for_entity`] routes only the
    /// plain folder kinds here, a view to its own provider; the user-view case
    /// pins the kind-aware read (its bound `ViewType`, a number included).
    #[tokio::test]
    async fn the_live_tv_top_parent_test_reads_the_collection_type_of_the_kind() {
        let fx = fixture().await;
        let row = |kind: BaseItemKind, data: &str| BaseItemEntity {
            type_: stored_type_name(kind).expect("type name").to_owned(),
            data: Some(data.to_owned()),
            ..Default::default()
        };
        let folder = row(BaseItemKind::Folder, r#"{"CollectionType":"livetv"}"#);
        assert!(
            fx.providers
                .folder_supported(&folder)
                .await
                .expect("folder")
        );
        let live_tv = row(BaseItemKind::UserView, r#"{"ViewType":10}"#);
        assert!(!fx.providers.folder_supported(&live_tv).await.expect("view"));
    }

    /// `FolderImageProvider` (`FolderImageProvider.cs` +
    /// `BaseFolderImageProvider.cs`): the `UserRootFolder` copies its first
    /// descendant's Primary verbatim — this is `CreateSingleImage`
    /// (`File.Copy`), NOT a collage. Verified on a live 10.11.8 pair, where the
    /// root's `poster.png` is byte-identical to the `Movies (synth)` library
    /// tile.
    ///
    /// The playlists folder in the same tree gets nothing: it is a
    /// `BasePluginFolder`, so `BaseItem.IsTopParent` is true and `Supports`
    /// rejects it — which is exactly what a real 10.11.8 database shows.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_user_root_copies_a_library_tile_and_skips_the_plugin_folder() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let tile = write_png(&media, "library-tile.png", [3, 4, 5]);
        let user_root = fx
            .seed(BaseItemKind::UserRootFolder, "Media Folders", None, None)
            .await;
        let aggregate = fx
            .seed(BaseItemKind::AggregateFolder, "root", None, None)
            .await;
        let library = fx
            .seed(BaseItemKind::CollectionFolder, "Movies", None, Some(&tile))
            .await;
        fx.persistence
            .set_parent_id(library, user_root)
            .await
            .expect("parent");
        fx.persistence
            .set_ancestors(library, &[user_root])
            .await
            .expect("ancestors");
        let playlists = fx
            .seed(BaseItemKind::PlaylistsFolder, "Playlists", None, None)
            .await;
        fx.persistence
            .set_parent_id(playlists, aggregate)
            .await
            .expect("parent");

        fx.providers.refresh_all().await.expect("pass");

        let primary = fx.primary_of(user_root).await.expect("root primary");
        assert!(primary.path.ends_with("poster.png"), "{}", primary.path);
        assert_eq!(
            std::fs::read(&primary.path).unwrap(),
            std::fs::read(&tile).unwrap(),
            "CreateSingleImage copies the file; it does not draw a collage"
        );
        assert!(
            fx.primary_of(playlists).await.is_none(),
            "a BasePluginFolder is IsTopParent, so FolderImageProvider skips it"
        );
    }

    /// gl-576 and gl-594: a refresh of the root recopies the user root's
    /// image — past the date gate when it runs every provider (a full
    /// refresh, or a Default one that is the root's first refresh), behind
    /// it otherwise — and never a locked root's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_refresh_recopies_the_roots_unless_locked() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let tile = write_png(&media, "library-tile.png", [3, 4, 5]);
        let user_root = fx
            .seed(BaseItemKind::UserRootFolder, "Media Folders", None, None)
            .await;
        let library = fx
            .seed(BaseItemKind::CollectionFolder, "Movies", None, Some(&tile))
            .await;
        fx.persistence
            .set_parent_id(library, user_root)
            .await
            .expect("parent");
        fx.persistence
            .set_ancestors(library, &[user_root])
            .await
            .expect("ancestors");
        // A copy drawn behind the gate, recording no refresh.
        let nothing = || -> BetweenFuture<'_> { Box::pin(async {}) };
        fx.providers
            .refresh_rows_between(&[drawn(user_root, false)], &nothing)
            .await
            .expect("pass");
        let copy = || async {
            std::fs::read(fx.primary_of(user_root).await.expect("primary").path).expect("read")
        };
        let first = copy().await;

        let default = MetadataRefreshOptions::default();
        let full = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::FullRefresh,
            ..MetadataRefreshOptions::default()
        };
        let never_refreshed =
            std::fs::read(write_png(&media, "library-tile.png", [6, 6, 6])).expect("tile");
        assert_ne!(first, never_refreshed);
        fx.providers
            .refresh_roots_between(&[BaseItemKind::UserRootFolder], &default, &nothing)
            .await
            .expect("first refresh");
        assert_eq!(
            copy().await,
            never_refreshed,
            "a never-refreshed root's first Default refresh runs every provider"
        );

        let recoloured =
            std::fs::read(write_png(&media, "library-tile.png", [9, 9, 9])).expect("tile");
        fx.providers
            .refresh_roots_between(&[BaseItemKind::UserRootFolder], &default, &nothing)
            .await
            .expect("gated");
        assert_eq!(
            copy().await,
            never_refreshed,
            "a refreshed root's current copy is behind its gate"
        );
        fx.providers
            .refresh_roots_between(&[BaseItemKind::UserRootFolder], &full, &nothing)
            .await
            .expect("forced");
        assert_eq!(copy().await, recoloured, "a forced refresh recopies");

        let mut row = fx
            .items
            .retrieve_item(user_root)
            .await
            .expect("read")
            .expect("row");
        row.is_locked = true;
        fx.persistence
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("lock");
        write_png(&media, "library-tile.png", [200, 200, 200]);
        fx.providers
            .refresh_roots_between(&[BaseItemKind::UserRootFolder], &full, &nothing)
            .await
            .expect("forced");
        assert_eq!(copy().await, recoloured, "a locked root is left alone");
    }

    /// gl-950: library validation opens with the `AggregateFolder`'s refresh
    /// too (`RootFolder.RefreshMetadata`): a never-refreshed aggregate runs
    /// every provider, recopying its first descendant's Primary past the date
    /// gate, and is stamped; its next refresh is behind the gate.
    #[tokio::test(flavor = "multi_thread")]
    async fn library_validation_refreshes_the_aggregate_root_too() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let tile = write_png(&media, "library-tile.png", [3, 4, 5]);
        let aggregate = fx
            .seed(BaseItemKind::AggregateFolder, "root", None, None)
            .await;
        let library = fx
            .seed(BaseItemKind::CollectionFolder, "Movies", None, Some(&tile))
            .await;
        fx.persistence
            .set_parent_id(library, aggregate)
            .await
            .expect("parent");
        fx.persistence
            .set_ancestors(library, &[aggregate])
            .await
            .expect("ancestors");
        // A copy drawn behind the gate, recording no refresh.
        let nothing = || -> BetweenFuture<'_> { Box::pin(async {}) };
        fx.providers
            .refresh_rows_between(&[drawn(aggregate, false)], &nothing)
            .await
            .expect("pass");
        let copy = || async {
            std::fs::read(fx.primary_of(aggregate).await.expect("primary").path).expect("read")
        };
        let recoloured =
            std::fs::read(write_png(&media, "library-tile.png", [6, 6, 6])).expect("tile");
        assert_ne!(copy().await, recoloured);

        let roots = [BaseItemKind::AggregateFolder, BaseItemKind::UserRootFolder];
        let default = MetadataRefreshOptions::default();
        fx.providers
            .refresh_roots_between(&roots, &default, &nothing)
            .await
            .expect("first refresh");
        assert_eq!(
            copy().await,
            recoloured,
            "a never-refreshed aggregate's first refresh runs every provider"
        );
        let stamped = || async {
            fx.items
                .retrieve_item(aggregate)
                .await
                .expect("read")
                .expect("row")
                .date_last_refreshed
        };
        let first = stamped().await;
        assert!(first.is_some(), "the aggregate's refresh is recorded");

        write_png(&media, "library-tile.png", [9, 9, 9]);
        fx.providers
            .refresh_roots_between(&roots, &default, &nothing)
            .await
            .expect("gated");
        assert_eq!(
            copy().await,
            recoloured,
            "a refreshed aggregate's current copy is behind its gate"
        );
        assert_eq!(stamped().await, first, "nothing changed, nothing saved");
    }

    /// A Live TV item's row is a source only from the internal metadata
    /// directory, the parent of the item-art root.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_tv_row_is_a_source_only_from_the_metadata_directory() {
        let fx = fixture().await;
        let logos = fx.tmp.path().join("metadata").join("logos");
        std::fs::create_dir_all(&logos).expect("logos");
        let inside = write_png(&logos, "inside.png", [1, 2, 3]);
        let outside = write_png(&fx.media_dir(), "outside.png", [4, 5, 6]);
        let album = fx.seed(BaseItemKind::PhotoAlbum, "Album", None, None).await;
        let channel = fx
            .seed(BaseItemKind::LiveTvChannel, "Channel", None, Some(&outside))
            .await;
        fx.persistence
            .set_parent_id(channel, album)
            .await
            .expect("parent");
        fx.persistence
            .set_ancestors(channel, &[album])
            .await
            .expect("ancestors");
        let row = fx.items.retrieve_item(album).await.unwrap().unwrap();

        let sources = fx
            .providers
            .sources_for(DynamicImageKind::PhotoAlbum, &row, album)
            .await
            .expect("sources");
        assert!(sources.is_empty(), "{sources:?}");

        seed_images(
            &fx.db,
            channel,
            &[image_info(ImageType::Primary, &inside, None)],
        )
        .await;
        let sources = fx
            .providers
            .sources_for(DynamicImageKind::PhotoAlbum, &row, album)
            .await
            .expect("sources");
        assert_eq!(sources, [inside]);
    }

    /// `PhotoAlbumImageProvider` (`BaseFolderImageProvider`): the first photo
    /// by sort name is copied verbatim, keeping its extension, as the album's
    /// Primary — and is not redone while current.
    #[tokio::test(flavor = "multi_thread")]
    async fn photo_album_copies_its_first_photo() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let album = fx
            .seed(BaseItemKind::PhotoAlbum, "Iceland", None, None)
            .await;
        let mut img = image::RgbImage::new(8, 8);
        for px in img.pixels_mut() {
            *px = image::Rgb([7, 7, 7]);
        }
        let later = media.join("zebra.jpg");
        img.save(&later).expect("jpg");
        let first = media.join("aurora.jpg");
        img.save(&first).expect("jpg");
        for (name, path) in [("zebra", &later), ("aurora", &first)] {
            let id = Uuid::new_v4();
            fx.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(id),
                    type_: stored_type_name(BaseItemKind::Photo).unwrap().to_owned(),
                    name: Some(name.to_owned()),
                    sort_name: Some(name.to_owned()),
                    parent_id: Some(guid_to_db(album)),
                    path: Some(path.to_string_lossy().into_owned()),
                    ..Default::default()
                }])
                .await
                .expect("photo");
            fx.persistence
                .set_ancestors(id, &[album])
                .await
                .expect("ancestors");
            seed_images(
                &fx.db,
                id,
                &[image_info(
                    ImageType::Primary,
                    &path.to_string_lossy(),
                    None,
                )],
            )
            .await;
        }

        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let primary = fx.primary_of(album).await.expect("album primary");
        assert!(primary.path.ends_with("folder.jpg"), "{}", primary.path);
        assert_eq!(
            std::fs::read(&primary.path).unwrap(),
            std::fs::read(&first).unwrap(),
            "the sort-name-first photo is the one copied"
        );
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 0);

        // With both files gone there is nothing to copy, and no failed draw to
        // repeat on every scan.
        for gone in [Path::new(&primary.path), first.as_path()] {
            std::fs::remove_file(gone).expect("remove");
        }
        let row = fx.items.retrieve_item(album).await.expect("read");
        assert_eq!(
            fx.providers
                .refresh_item(&row.expect("album"), false)
                .await
                .expect("no error"),
            ItemUpdateType::None
        );
    }

    /// `MusicAlbumImageProvider`: an album copies its first child that is no
    /// folder and has a Primary; a folder below it with one is no source.
    #[tokio::test]
    async fn a_music_album_copies_its_first_file_never_a_folder() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let album = fx
            .seed(BaseItemKind::MusicAlbum, "Kind of Blue", None, None)
            .await;
        let child = |kind: BaseItemKind, name: &str, colour: u8| {
            let path = media.join(format!("{name}.png"));
            image::RgbImage::from_pixel(4, 4, image::Rgb([colour, 0, 0]))
                .save(&path)
                .expect("png");
            (Uuid::new_v4(), kind, name.to_owned(), path)
        };
        let folder = child(BaseItemKind::Folder, "A folder", 10);
        let track = child(BaseItemKind::Audio, "Z track", 20);
        for (id, kind, name, path) in [&folder, &track] {
            fx.persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(*id),
                    type_: stored_type_name(*kind).unwrap().to_owned(),
                    name: Some(name.clone()),
                    sort_name: Some(name.clone()),
                    is_folder: *kind == BaseItemKind::Folder,
                    parent_id: Some(guid_to_db(album)),
                    ..Default::default()
                }])
                .await
                .expect("child");
            fx.persistence
                .set_ancestors(*id, &[album])
                .await
                .expect("ancestors");
            if *kind == BaseItemKind::Folder {
                seed_images(
                    &fx.db,
                    *id,
                    &[image_info(
                        ImageType::Primary,
                        &path.to_string_lossy(),
                        None,
                    )],
                )
                .await;
            }
        }
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 0);
        assert!(
            fx.primary_of(album).await.is_none(),
            "a folder is no source"
        );

        seed_images(
            &fx.db,
            track.0,
            &[image_info(
                ImageType::Primary,
                &track.3.to_string_lossy(),
                None,
            )],
        )
        .await;
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let copy = fx.primary_of(album).await.expect("album primary");
        assert_eq!(
            std::fs::read(&copy.path).unwrap(),
            std::fs::read(&track.3).unwrap()
        );
        // Its copy is not drawn again by date (`HasChangedByDate`).
        std::fs::File::options()
            .write(true)
            .open(&copy.path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 0);
    }

    /// A row whose Primary is current is settled by its window's one image
    /// read, without a read of its own, only while every file it names is
    /// there: one with a missing file is refreshed, which drops it
    /// (`ValidateImages`).
    #[tokio::test]
    async fn a_current_row_with_a_missing_file_is_still_validated() {
        let fx = fixture().await;
        let media = fx.media_dir();
        let album = fx
            .seed(BaseItemKind::PhotoAlbum, "Iceland", None, None)
            .await;
        let photo_path = media.join("aurora.png");
        image::RgbImage::from_pixel(8, 8, image::Rgb([7, 7, 7]))
            .save(&photo_path)
            .expect("png");
        let photo = Uuid::new_v4();
        fx.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(photo),
                type_: stored_type_name(BaseItemKind::Photo).unwrap().to_owned(),
                name: Some("aurora".to_owned()),
                parent_id: Some(guid_to_db(album)),
                path: Some(photo_path.to_string_lossy().into_owned()),
                ..Default::default()
            }])
            .await
            .expect("photo");
        fx.persistence
            .set_ancestors(photo, &[album])
            .await
            .expect("ancestors");
        let photo_image = image_info(ImageType::Primary, &photo_path.to_string_lossy(), None);
        seed_images(&fx.db, photo, std::slice::from_ref(&photo_image)).await;
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 1);
        let primary = fx.primary_of(album).await.expect("album primary");

        let gone = media.join("gone-backdrop.png");
        seed_images(
            &fx.db,
            album,
            &[
                primary.clone(),
                image_info(ImageType::Backdrop, &gone.to_string_lossy(), None),
            ],
        )
        .await;
        assert_eq!(fx.providers.refresh_all().await.expect("pass").generated, 0);
        assert_eq!(
            fx.items.get_image_infos(album).await.unwrap(),
            vec![primary]
        );
    }

    /// The album's photo is copied off the runtime worker, so a copy from a
    /// slow mount never holds it: on a runtime with one worker, a task still
    /// runs while the copy waits on its destination (a FIFO the test reads the
    /// photo out of, too small to hold it; `std::fs::copy` refuses a FIFO as
    /// its source).
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_photo_copy_leaves_the_runtime_worker_free() {
        use std::io::Read as _;
        use std::time::Duration;

        let fx = fixture().await;
        let media = fx.media_dir();
        let album = fx
            .seed(BaseItemKind::PhotoAlbum, "Iceland", None, None)
            .await;
        let photo = media.join("aurora.jpg");
        // Larger than a pipe's buffer, so the copy waits for the reader.
        std::fs::write(&photo, vec![7_u8; 1 << 20]).expect("photo");
        let id = Uuid::new_v4();
        fx.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(id),
                type_: stored_type_name(BaseItemKind::Photo).unwrap().to_owned(),
                name: Some("aurora".to_owned()),
                parent_id: Some(guid_to_db(album)),
                path: Some(photo.to_string_lossy().into_owned()),
                ..Default::default()
            }])
            .await
            .expect("photo");
        fx.persistence
            .set_ancestors(id, &[album])
            .await
            .expect("ancestors");
        seed_images(
            &fx.db,
            id,
            &[image_info(
                ImageType::Primary,
                &photo.to_string_lossy(),
                None,
            )],
        )
        .await;
        let art = own_art_dir(&fx.tmp.path().join("metadata").join("library"), album);
        std::fs::create_dir_all(&art).expect("art dir");
        // Nothing reads it back: the image probe answers 0x0 for a zero-length
        // file (the FIFO) without opening it, which would block forever.
        let output = art.join("folder.jpg");
        let status = std::process::Command::new("mkfifo")
            .arg(&output)
            .status()
            .expect("mkfifo runs");
        assert!(status.success(), "mkfifo {}", output.display());

        let copying = Arc::new(tokio::sync::Notify::new());
        let (ran, waited) = std::sync::mpsc::channel();
        let task = {
            let copying = Arc::clone(&copying);
            tokio::spawn(async move {
                copying.notified().await;
                ran.send(()).ok();
            })
        };
        let reader = std::thread::spawn(move || {
            // Opening the read end waits for the copy to open the write end.
            let mut fifo = std::fs::File::open(&output).expect("fifo");
            copying.notify_one();
            let starved = waited.recv_timeout(Duration::from_secs(2)).is_err();
            let mut copied = Vec::new();
            fifo.read_to_end(&mut copied).expect("read the copy");
            (starved, copied)
        });
        // On the worker: the test's own future runs on the thread that started it.
        let report = tokio::spawn(async move { fx.providers.refresh_all().await })
            .await
            .expect("the pass finished")
            .expect("pass");

        assert_eq!(report.generated, 1);
        let (starved, copied) = reader.join().expect("reader");
        assert_eq!(copied, std::fs::read(&photo).expect("photo"));
        assert!(!starved, "the copy held the only worker");
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("the task never ran")
            .expect("the task ran");
    }

    /// `ArtistImageProvider` yields no sources upstream, so an artist row is
    /// never given a generated Primary.
    #[tokio::test(flavor = "multi_thread")]
    async fn artist_provider_generates_nothing() {
        let fx = fixture().await;
        let artist = fx
            .seed(BaseItemKind::MusicArtist, "Miles Davis", None, None)
            .await;
        let row = fx.items.retrieve_item(artist).await.unwrap().unwrap();
        assert_eq!(
            DynamicImageKind::for_entity(&row),
            Some(DynamicImageKind::MusicArtist)
        );
        let found = ArtistSources::image_paths();
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(
            fx.providers.refresh_item(&row, true).await.expect("artist"),
            ItemUpdateType::None
        );
        assert!(fx.primary_of(artist).await.is_none());
    }

    #[test]
    fn kinds_map_to_their_providers() {
        let row = |kind: BaseItemKind| BaseItemEntity {
            type_: stored_type_name(kind).unwrap().to_owned(),
            ..Default::default()
        };
        assert_eq!(
            DynamicImageKind::for_entity(&row(BaseItemKind::Genre)),
            Some(DynamicImageKind::Genre)
        );
        assert_eq!(
            DynamicImageKind::for_entity(&row(BaseItemKind::MusicGenre)),
            Some(DynamicImageKind::MusicGenre)
        );
        assert_eq!(
            DynamicImageKind::for_entity(&row(BaseItemKind::Playlist)),
            Some(DynamicImageKind::Playlist)
        );
        assert_eq!(
            DynamicImageKind::for_entity(&row(BaseItemKind::PhotoAlbum)),
            Some(DynamicImageKind::PhotoAlbum)
        );
        assert_eq!(
            DynamicImageKind::for_entity(&row(BaseItemKind::Movie)),
            None
        );
        let id = Uuid::parse_str("a1b2c3d4-0000-0000-0000-000000000001").unwrap();
        let image = |path: &str| ItemImageInfo {
            path: path.to_owned(),
            image_type: ImageType::Primary,
            date_modified: Utc::now(),
            width: 0,
            height: 0,
            blur_hash: None,
        };
        let root = Path::new("/m/lib");
        let ours = format!("/m/lib/{}/primary.png", guid_to_db(id));
        assert!(is_own_image(root, id, &image(&ours)));
        // Jellyfin's sharded folder.
        assert!(is_own_image(
            root,
            id,
            &image("/m/lib/a1/a1b2c3d4000000000000000000000001/folder.jpg")
        ));
        // A sibling folder that only shares the prefix, a file beside the
        // item, and a remote image are not.
        assert!(!is_own_image(
            root,
            id,
            &image(&format!("/m/lib/{}X/primary.png", guid_to_db(id)))
        ));
        assert!(!is_own_image(root, id, &image("/media/Genre/folder.jpg")));
        assert!(!is_own_image(root, id, &image("https://e.test/a.jpg")));
    }

    /// Only the item's own earlier Primary is replaced: never the new file
    /// itself (in any case), a file outside its folders (beside the media, or
    /// reached through a link out of them), or a file another of its rows
    /// still names.
    #[test]
    fn only_the_items_own_replaced_primary_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        let id = Uuid::from_u128(0x1575);
        let row = |path: &Path, image_type| ItemImageInfo {
            path: path.to_string_lossy().into_owned(),
            image_type,
            date_modified: Utc::now(),
            width: 0,
            height: 0,
            blur_hash: None,
        };
        let earlier = earlier_art_dir(&root, id);
        std::fs::create_dir_all(&earlier).unwrap();
        let old = earlier.join("primary.png");
        std::fs::write(&old, b"old").unwrap();
        let output = own_art_dir(&root, id).join("poster.png");
        let replaced =
            |images: &[ItemImageInfo], output: &Path| replaced_primary(&root, id, images, output);
        assert_eq!(
            replaced(&[row(&old, ImageType::Primary)], &output),
            Some(old.clone())
        );
        assert_eq!(
            replaced(&[row(&old, ImageType::Logo)], &output),
            None,
            "no Primary"
        );
        let upper = PathBuf::from(old.to_string_lossy().replace("primary.png", "PRIMARY.PNG"));
        assert_eq!(
            replaced(&[row(&old, ImageType::Primary)], &upper),
            None,
            "the new file"
        );
        assert_eq!(
            replaced(
                &[row(&old, ImageType::Primary), row(&old, ImageType::Thumb)],
                &output
            ),
            None,
            "another row names it"
        );
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("poster.jpg"), b"user").unwrap();
        assert_eq!(
            replaced(
                &[row(&media.join("poster.jpg"), ImageType::Primary)],
                &output
            ),
            None,
            "beside the media"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&media, earlier.join("out")).unwrap();
            assert_eq!(
                replaced(
                    &[row(
                        &earlier.join("out").join("poster.jpg"),
                        ImageType::Primary
                    )],
                    &output
                ),
                None,
                "through a link out of its folders"
            );
        }
        remove_replaced_file(id, &old);
        assert!(!old.exists());
        remove_replaced_file(id, &old);
    }

    #[test]
    fn regeneration_removes_stale_primaries_of_other_extensions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("poster.jpg"), b"old").unwrap();
        std::fs::write(dir.join("backdrop.jpg"), b"keep").unwrap();
        let keep = dir.join("poster.png");
        std::fs::write(&keep, b"new").unwrap();
        remove_other_primaries(dir, "poster", &keep);
        assert!(!dir.join("poster.jpg").exists());
        assert!(dir.join("backdrop.jpg").exists());
        assert!(keep.exists());
    }

    /// The subtree-driven folder source query returns what the probed one
    /// does: a photo anywhere below the album (files before folders, then by
    /// sort name), never one from a sibling album, even one that sorts first.
    #[tokio::test(flavor = "multi_thread")]
    async fn folder_source_query_reads_the_same_rows_either_way() {
        let fx = fixture().await;
        let library = fx
            .seed(BaseItemKind::CollectionFolder, "Photos", None, None)
            .await;
        let poster = write_png(&fx.media_dir(), "photo.png", [9, 9, 9]);
        let row = |kind: BaseItemKind, name: &str, parent: Uuid| BaseItemEntity {
            id: guid_to_db(Uuid::new_v4()),
            type_: stored_type_name(kind).expect("type name").to_owned(),
            name: Some(name.to_owned()),
            sort_name: Some(name.to_owned()),
            parent_id: Some(guid_to_db(parent)),
            is_folder: kind == BaseItemKind::PhotoAlbum,
            ..Default::default()
        };
        let add = async |kind: BaseItemKind, name: &str, ancestors: &[Uuid]| {
            let entity = row(kind, name, ancestors[0]);
            let id = Uuid::parse_str(&entity.id).expect("id");
            fx.persistence
                .save_items(std::slice::from_ref(&entity))
                .await
                .expect("row");
            fx.persistence
                .set_ancestors(id, ancestors)
                .await
                .expect("ancestors");
            seed_images(&fx.db, id, &[image_info(ImageType::Primary, &poster, None)]).await;
            id
        };
        let album = add(BaseItemKind::PhotoAlbum, "m-album", &[library]).await;
        let sibling = add(BaseItemKind::PhotoAlbum, "z-sibling", &[library]).await;
        add(BaseItemKind::Photo, "0-elsewhere", &[sibling, library]).await;
        let nested = add(BaseItemKind::PhotoAlbum, "a-nested", &[album, library]).await;
        let deep = add(BaseItemKind::Photo, "b-deep", &[nested, album, library]).await;
        let own = add(BaseItemKind::Photo, "c-own", &[album, library]).await;

        let driven = folder_sources_query(album);
        assert!(driven.drive_from_parent_subtree);
        let ids = |q: InternalItemsQuery| {
            let items = Arc::clone(&fx.items);
            async move { items.get_item_ids(&q).await.expect("ids") }
        };
        // The whole ordered set, then the source the provider takes.
        let all = InternalItemsQuery {
            limit: None,
            ..driven.clone()
        };
        let probed = InternalItemsQuery {
            drive_from_parent_subtree: false,
            ..all.clone()
        };
        assert_eq!(ids(probed).await, [deep, own, nested]);
        assert_eq!(ids(all).await, [deep, own, nested]);
        assert_eq!(
            ids(driven).await,
            [deep],
            "the photo below, before the folder"
        );
    }

    /// gl-1278: a folder's source query reads that folder's subtree, not the
    /// library. Probed from every `BaseItems` row, each draw or re-check of a
    /// folder or photo album read the whole table (13 ms a folder at 24k rows).
    #[tokio::test(flavor = "multi_thread")]
    async fn folder_source_query_is_driven_by_the_folders_subtree() {
        use crate::translate_query::{QueryShape, build_query};

        let query = build_query(&folder_sources_query(Uuid::new_v4()), QueryShape::IdsOnly);
        let plan = crate::latest_tv_repository::explain(&test_db().await, query).await;
        assert!(
            plan.contains("SEARCH a USING INDEX IX_AncestorIds_ParentItemId (ParentItemId=?)"),
            "{plan}"
        );
        assert!(
            plan.starts_with("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
            "{plan}"
        );
    }

    /// The pass draws a music album's copy of its track's cover before the
    /// collages that sample album covers.
    #[test]
    fn a_music_album_is_drawn_before_the_collages_that_sample_it() {
        let at = |kind| PASS_KINDS.iter().position(|&k| k == kind).unwrap();
        assert!(at(BaseItemKind::MusicAlbum) < at(BaseItemKind::MusicGenre));
        assert!(at(BaseItemKind::MusicAlbum) < at(BaseItemKind::Playlist));
    }

    /// gl-1482: the closing pass lists a kind's ids, not its rows, and reads
    /// the rows a window at a time. Only the projection may change: the same
    /// plan keeps the rows' order, ties included, so the pass draws them in
    /// the order it did.
    #[tokio::test(flavor = "multi_thread")]
    async fn ids_list_kinds_in_the_row_order() {
        use crate::latest_tv_repository::explain;
        use crate::translate_query::{QueryShape, build_query};

        let db = test_db().await;
        for kind in [BaseItemKind::Folder, BaseItemKind::PhotoAlbum] {
            let ids = explain(&db, build_query(&kind_query(kind), QueryShape::IdsOnly)).await;
            let rows = explain(&db, build_query(&kind_query(kind), QueryShape::FullRows)).await;
            assert_eq!(ids, rows, "{kind:?}");
        }
    }

    /// An image whose file is gone is logged as not found (`warn!`), one that
    /// cannot be decoded as unmeasurable (`debug!`), and a truncated one whose
    /// header still gives its size as having no blurhash (`warn!`), each with
    /// the item, the image type and the path (gl-384,
    /// `LibraryManager.UpdateImagesAsync`); the unreadable ones get an empty
    /// hash, as upstream stores, and the missing one none.
    #[tokio::test]
    async fn an_unreadable_image_is_logged_with_its_item_type_and_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let processor =
            DrawingProcessor::new(Arc::new(ImageCrateEncoder::new()), tmp.path().join("cache"));
        let item = Uuid::new_v4();
        let missing = tmp.path().join("gone.png").to_string_lossy().into_owned();
        let garbage = tmp.path().join("garbage.png");
        std::fs::write(&garbage, b"not an image").expect("write");
        let garbage = garbage.to_string_lossy().into_owned();
        let truncated = write_png(tmp.path(), "truncated.png", [200, 20, 20]);
        let bytes = std::fs::read(&truncated).expect("read");
        std::fs::write(&truncated, &bytes[..bytes.len() / 2]).expect("truncate");

        let logs = crate::test_support::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .finish(),
        );
        for (path, image_type, size, level, message) in [
            (
                &missing,
                ImageType::Backdrop,
                (0, 0),
                "WARN",
                "image not found",
            ),
            (
                &garbage,
                ImageType::Logo,
                (0, 0),
                "DEBUG",
                "unable to determine image dimensions",
            ),
            (
                &truncated,
                ImageType::Primary,
                (24, 36),
                "WARN",
                "cannot compute blurhash",
            ),
        ] {
            let mut info = image_info(image_type, path, None);
            fill_image_metadata(&processor, item, path, &mut info).await;
            assert_eq!((info.width, info.height), size, "{path}");
            // A missing file is left as it is; an unreadable one gets
            // upstream's empty blurhash.
            assert_eq!(
                info.blur_hash.as_deref(),
                (*path != missing).then_some(""),
                "{path}"
            );

            let text = logs.text();
            let line = text
                .lines()
                .find(|line| line.contains(message))
                .unwrap_or_else(|| panic!("no {message:?} line: {text}"));
            for expected in [
                level.to_owned(),
                format!("item_id={item}"),
                format!("image_type={image_type:?}"),
                format!("path={path}"),
            ] {
                assert!(line.contains(&expected), "{expected} missing: {line}");
            }
        }
    }
}
