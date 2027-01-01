//! [`FerrofinDtoService`] — the concrete `DtoService` (entity → `BaseItemDto`).
//!
//! Port of `Emby.Server.Implementations.Dto.DtoService`. This is the presentation
//! seam: it turns a persisted [`BaseItemEntity`] row into the wire-shaped
//! [`BaseItemDto`] the API returns, honoring the field/image toggles carried by
//! [`DtoOptions`].
//!
//! ## Port shape
//!
//! The C# `DtoService` walks a live `BaseItem` domain object whose subclasses
//! (`Video`/`Episode`/`Season`/`Series`/`Audio`/`Photo`/…) expose typed
//! properties. Ferrofin has no such object graph — a DTO is built from a flat
//! [`BaseItemEntity`] row plus the row's [`BaseItemKind`] (recovered from the
//! stored `Type` name via [`kind_from_type_name`]). The many `item is Foo`
//! type-tests therefore become `match`es on the kind, and the multi-value
//! columns (`Genres`/`Studios`/`Artists`/`AlbumArtists`/`Tags`/
//! `ProductionLocations`) are the row's pipe-delimited strings rather than
//! navigation collections.
//!
//! ## Injected siblings (composition root, Wave 8)
//!
//! Every collaborator the C# constructor takes is an `Arc<dyn Trait>` here:
//! [`LibraryManager`] (people/artist/name-id lookups + name-item counts),
//! [`UserDataManager`] (play-state), [`ItemCountService`] (child counts),
//! [`ImageProcessor`] (cache tags + blurhashes), [`MediaSourceManager`] (media
//! sources/streams), [`ChapterManager`] and [`TrickplayManager`]. The
//! "Links" row (`ExternalUrls`) is built in-crate from the page's already
//! batched provider ids — see [`ferrofin_providers::external_urls`]. The
//! `server_id` string the C# code reads
//! from `IApplicationHost.SystemId` is supplied at construction (the app host is
//! not part of this seam). Item images (`BaseItemImageInfos`) have no repository
//! trait, so they are read directly through the injected [`Database`] handle,
//! exactly as the sibling managers read `ferrofin-db` for data with no repository
//! surface.
//!
//! ## Live TV
//!
//! A library video a DVR capture is still writing answers `Type: Recording`,
//! `CanDownload: false` and no run time, with the capture's own facts
//! (`DtoService.cs:443-456`, `LiveTvManager.AddInfoToRecordingDto`); the files
//! being written are `LiveTvManager::active_recording_paths`, which
//! `CanDelete` reads too. LiveTV channel/programme enrichment runs through the
//! late-bound Live TV manager, and `CanDelete` is upstream's `CanDelete(user)`
//! in full (`crate::item_deletion::can_delete`).

// The DTO assembly copies dozens of scalar/collection fields straight from the
// item row onto a fresh, `Option`-valued DTO field (`dto.name =
// item.name.clone()`). `clone_from` cannot help there — the target is a distinct
// `Option` being set for the first time — and rewriting each as
// `dto.name.clone_from(&item.name)` reads worse across the mapping, so the lint
// is allowed for this module.
#![allow(clippy::assigning_clones)]

use ferrofin_model::configuration::{PathSubstitution, path_after_network_substitution};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::{BaseItemEntity, BaseItemImageInfoEntity};
use ferrofin_db::sql;

use crate::virtual_paths::VirtualPathExpander;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::{BaseItemKind, CollectionType, MediaType};
use ferrofin_model::dto::{
    BaseItemDto, BaseItemPerson, ItemCounts, NameGuidPair, TrickplayInfoDto, UserItemDataDto,
};
use ferrofin_model::entities::{ExtraType, ImageType, LocationType};
use ferrofin_model::querying::ItemFields;
use uuid::Uuid;

use ferrofin_traits::chapters::ChapterManager;
use ferrofin_traits::drawing::ImageProcessor;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    ContentPermissions, LibraryManager, MediaSourceManager, UserDataManager,
    image_type_allows_multiple,
};
use ferrofin_traits::options::{
    DtoOptions, InternalItemsQuery, ItemImageInfo, live_tv_image_is_internal,
};
use ferrofin_traits::page_rules::{
    HiddenDetails, PageRuleStore, PageRules, belongs_to, hidden_details,
};
use ferrofin_traits::persistence::{ExtraCounts, ItemCountService, NameItemRow};
use ferrofin_traits::trickplay::TrickplayManager;
use ferrofin_util::directory_path::DirectoryPath;

use crate::db_error::db_err;
use crate::item_type_lookup::kind_from_type_name;

/// The most chains of reads a page runs side by side, and the most folders it
/// counts at once. 2 to 8 is sensible: each takes a connection, and a few
/// chains take a second or third one for a moment.
const READS_AT_ONCE: usize = 4;

/// How many chains of reads a page runs side by side, by its database and the
/// connections `idle` in the pool as it starts.
///
/// On PostgreSQL each read is a round trip, so a page uses the idle
/// connections, up to [`READS_AT_ONCE`]. A page that queued many reads for a
/// busy pool would make every other request wait for them. On SQLite a read is
/// so short that a page gains little, and each further connection keeps a few
/// MiB.
fn reads_at_once(backend: sql::Backend, idle: usize) -> usize {
    match backend {
        sql::Backend::Sqlite => 1,
        sql::Backend::Postgres => idle.clamp(1, READS_AT_ONCE),
    }
}

/// How the projected rows were read, which decides what upstream had loaded
/// on them before projecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowRead {
    /// `RetrieveItem`: one row by id, provider ids always included
    /// (v12.4 `BaseItemRepository.Querying.cs:568-574`); projected as
    /// `GetBaseItemDto`.
    ById,
    /// A list query: provider ids only for `ItemFields.ProviderIds`
    /// (`ApplyNavigations`, v12.4 `BaseItemRepository.QueryBuilding.cs:257-260`);
    /// projected as `GetBaseItemDtos`.
    List,
    /// A playlist's or box set's members: `Folder.ResolveLinkedChildren` with
    /// every field (v12.2 Folder.cs:1819-1873), or a box set's per-member
    /// `GetLinkedChild` by id; projected as `GetBaseItemDtos`.
    LinkedChildren,
}

/// Relation rows bulk-loaded for a whole page of items, so `build_dto` needs
/// no per-item queries for them (list endpoints); absent entries mean "no rows"
/// for that item, not "not prefetched".
#[derive(Default)]
struct Prefetched {
    /// Counts of owned extras, loaded only when either count field is requested.
    extra_counts: HashMap<Uuid, ExtraCounts>,
    /// The configured `PathSubstitutions`, read once per page when the `Path`
    /// or `MediaSources` field is requested.
    path_substitutions: Vec<PathSubstitution>,
    /// What plugins put on item pages and hide there, read once per page for a
    /// user or when the `ExternalUrls` field is requested.
    page_rules: Vec<Arc<PageRules>>,
    /// Image rows per item id, by type then insertion order (`rowid`).
    images: HashMap<Uuid, Vec<ItemImageInfo>>,
    /// The requesting user's play-state per item id.
    user_data: HashMap<Uuid, UserItemDataDto>,
    /// Media streams per item id (populated when EITHER the `MediaStreams` or
    /// the `MediaSources` field is requested), so a page builds them in one
    /// query instead of N. Read up to three times — see [`take_or_clone`].
    media_streams: HashMap<Uuid, Vec<ferrofin_model::entities_media::MediaStream>>,
    /// Media attachments per item id (when `MediaSources` is requested).
    media_attachments: HashMap<Uuid, Vec<ferrofin_model::entities_media::MediaAttachment>>,
    /// Provider-id maps per item id (populated when EITHER the `ProviderIds`
    /// or the `ExternalUrls` field is requested — the "Links" row is built from
    /// the same ids, so one batch read serves both).
    provider_ids: HashMap<Uuid, HashMap<String, String>>,
    /// `DisplayOrder` per *series* id, for the seasons/episodes on the page:
    /// TMDB emits a season/episode link only for a series in aired order, and
    /// the value lives in the SERIES' `Data` blob, not the child's.
    series_display_order: HashMap<Uuid, String>,
    /// Album name per *PhotoAlbum* id, for the photos on the page: a photo's
    /// `Album`/`AlbumId` come from its parent album (C# `Photo.AlbumEntity`),
    /// and one batch read serves the whole page.
    photo_album_names: HashMap<Uuid, String>,
    /// Provider-id maps per *series* id, for the seasons/episodes on the page:
    /// their IMDb/TMDB links are built from the owning series' id, not their
    /// own (C# `ImdbExternalUrlProvider`/`TmdbExternalUrlProvider`).
    series_provider_ids: HashMap<Uuid, HashMap<String, String>>,
    /// The page's seasons'/episodes' SERIES rows, keyed by series id, mapped to
    /// the series' pipe-joined `Studios` column — the source of `SeriesStudio`,
    /// which is `series.Studios.FirstOrDefault()` and therefore lives on a row
    /// the projected item is not.
    series_studios: HashMap<Uuid, String>,
    /// Locked metadata fields per item id (populated only when the
    /// `Settings` field is requested — the gate `LockedFields` rides on).
    locked_fields: HashMap<Uuid, Vec<ferrofin_model::entities::MetadataField>>,
    /// Credited people per item id (populated only when the `People` field is
    /// requested, and only for items whose kind supports people), so a page's
    /// cast/crew loads in one query.
    people: HashMap<Uuid, Vec<ferrofin_db::entities::base_items::PeopleEntity>>,
    /// Image rows per *person* id, for the whole page's cast/crew at once, so the
    /// primary-image tag lookup does not re-query per person per item.
    person_images: HashMap<Uuid, Vec<ItemImageInfo>>,
    /// The expanded `Path` of each credited person with a Primary image: the
    /// person's tag hashes it (`GetTagAndFillBlurhash(dto, entity, Primary)`
    /// → `GetImageCacheTag(entity.Path, …)`).
    person_paths: HashMap<Uuid, String>,
    /// By-name item id per clean name, bucketed by the by-name kind (`Studio`,
    /// `Genre`, `MusicGenre`, `MusicArtist`), for every studio/genre/artist name
    /// across the page, so `attach_studios`/`_genres`/`_artists` resolve from
    /// memory instead of a query per name. Nested (not keyed by a
    /// `(BaseItemKind, String)` tuple) so a lookup borrows the clean `&str`
    /// instead of allocating a key per name per item.
    by_name_ids: HashMap<BaseItemKind, HashMap<String, Uuid>>,
    /// The clean value ([`crate::text_util::get_clean_value`]) of every distinct
    /// studio/genre/artist name on the page, computed once by the prefetch that
    /// already had to compute it to build `by_name_ids`. `Prefetched::by_name_id`
    /// reads it instead of re-cleaning the same name once per item.
    clean_values: HashMap<String, String>,
    /// How a genre, music genre or studio name with no row derives its id
    /// (the service's [`FerrofinDtoService::with_by_name_identity`]).
    by_name_identity: Option<crate::item_type_lookup::ByNameIdentity>,
    /// Chapters per item id (populated only when the `Chapters` field is requested).
    chapters: HashMap<Uuid, Vec<ferrofin_model::entities_media::ChapterInfo>>,
    /// The trickplay rows of every media source a page video lists, by source
    /// (item) id, width by width (populated only when the `Trickplay` field is
    /// requested). A version on several page videos' lists is read once.
    trickplay: HashMap<Uuid, HashMap<i32, ferrofin_db::entities::playback::TrickplayInfoEntity>>,
    /// Each page video's local media source ids, in `GetMediaSources` order
    /// ([`crate::video_versions::VersionRows::local_media_source_ids`]): the
    /// sources its `Trickplay` manifest lists (populated with `trickplay`).
    trickplay_sources: HashMap<Uuid, Vec<Uuid>>,
    /// Direct-child counts per folder item id (populated only when the
    /// `ChildCount` field is requested and a user is present).
    child_counts: HashMap<Uuid, i32>,
    /// Linked-children counts (`Folder.LinkedChildren.Length`) for the page's
    /// `MusicAlbum`/`Season`/`Playlist` rows, populated only when a user is
    /// present. Backs the second half of upstream's ChildCount shortcut, which
    /// runs with no `ItemFields` gate — so it cannot ride on `child_counts`,
    /// which is field-gated.
    linked_child_counts: HashMap<Uuid, i32>,
    /// Played/total leaf-descendant counts per folder item id (populated when
    /// user data is enabled and a user is present), for folder `UnplayedItemCount`.
    played_counts: HashMap<Uuid, ferrofin_traits::persistence::PlayedAndTotal>,
    /// The rows the page items' version groups reach (populated only when
    /// the `MediaSources` field is requested), so a video with versions
    /// reports all of them as sources without a per-item query.
    versions: crate::video_versions::VersionRows,
    /// Of the rows in `versions`, those the user may open (populated only for
    /// a user, on a page holding versions); `None` means every one.
    version_visible: Option<std::collections::HashSet<Uuid>>,
    /// The user's data for the page's version groups (populated only for a
    /// user, with `MediaSources` or user data, on a page holding versions),
    /// which puts the version being resumed first: a page item's is the
    /// page's own, and a version off the page the user never wrote is absent.
    version_user_data: HashMap<Uuid, ferrofin_model::dto::UserItemDataDto>,
    /// For each page video with versions (and user data, for a user), the
    /// version played last, whose completion its `UserData` takes
    /// (`GetResumeUserDataBatch`).
    version_resume: HashMap<Uuid, crate::video_versions::VersionResumeData>,
    /// The `(AudioStreamIndex, SubtitleStreamIndex)` the user remembers for
    /// each page video (populated only for a user, with `MediaSources`; an
    /// item remembering neither is absent) — `SetDefaultAudioAndSubtitle
    /// StreamIndices`' `GetUserData(user, item)`, read once for the page.
    remembered_streams: HashMap<Uuid, (Option<i32>, Option<i32>)>,
    /// `OriginalLanguage` per *series* id, for the page's episodes that have
    /// none of their own (populated only for a user, with
    /// `MediaSources`): their inherited original language, which the default
    /// audio stream follows.
    series_original_languages: HashMap<Uuid, String>,
    /// The user's playback permissions (populated only for a user, with
    /// `MediaSources`), which overwrite each source's `SupportsTranscoding`/
    /// `SupportsDirectStream` (`MediaSourceManager.cs:409-417`).
    playback_permissions: Option<ferrofin_traits::library::PlaybackPermissions>,
    /// How many alternate versions each primary has (populated when either
    /// the `MediaSources` or the `MediaSourceCount` field is requested; a
    /// primary with none is absent). Keyed by the PRIMARY, which for a page
    /// item that is itself an alternate is an off-page row — the count read
    /// covers those primaries too, the full-row read above never does.
    alternate_counts: HashMap<Uuid, usize>,
    /// The page's video item ids that carry a subtitle stream. Backs the
    /// unconditional `HasSubtitles` on video DTOs (C# emits it outside the
    /// `ItemFields` system) via one ids-only query per page.
    has_subtitles: std::collections::HashSet<Uuid>,
    /// The page's `Audio` ids carrying a lyric stream — the DTO's `HasLyrics`,
    /// which C# emits on every `Audio` DTO outside the `ItemFields` system
    /// (v10.11.8 `DtoService.cs:308-311`; `:421` on upstream master), so it
    /// must be `false` and not absent when there is none.
    has_lyrics: std::collections::HashSet<Uuid>,
    /// The requesting user's content permissions (populated only when the
    /// `CanDelete`/`CanDownload`/`PlayAccess` fields are requested and a user is present),
    /// so the whole page gates on one permissions query.
    content_permissions: Option<ContentPermissions>,
    /// Everything the page's `CanDelete` reads besides the rows (empty unless
    /// the field is requested) — see [`FerrofinDtoService::delete_facts`].
    delete_facts: crate::item_deletion::DeleteFacts,
    /// The files live captures are writing, each as it is and as stored
    /// ([`FerrofinDtoService::active_recordings`]), for the recording rewrite.
    active_recordings: std::collections::HashSet<String>,
    /// The per-NAME `Person` item id for each credited name on the page, so
    /// `People[].Id` points at the favoritable by-name item. Keyed by the credit
    /// row's name *as stored*: the prefetch resolves names case-insensitively
    /// and then registers the resolved id under every raw spelling it saw, so
    /// `attach_people` looks up by `&str` instead of lowercasing per credit.
    person_ids_by_name: HashMap<String, Uuid>,
    /// The page's image-display parents — every hop of the inherited-images
    /// walk, plus the series/season/album rows the Episode/Season/Audio
    /// blocks read whether or not images are enabled.
    image_parents: ImageParentGraph,
    /// Image rows per parent id in [`Self::image_parents`], read in the
    /// page's one `BaseItemImageInfos` query.
    parent_images: HashMap<Uuid, Vec<ItemImageInfo>>,
    /// Ids that some item on the page lists as a version or a primary (every
    /// row in `versions`). Their `media_streams` and `media_attachments`
    /// entries are read again while projecting that OTHER item, so they must
    /// survive their own item's projection — see [`take_or_clone`].
    alt_referenced: std::collections::HashSet<Uuid>,
}

/// Takes an item's prefetched entry instead of cloning it, when this is the
/// item's only occurrence on the page.
///
/// A prefetched map is built once per page and, with the exceptions below,
/// read once per item, so the clone the read used to make was pure waste — the
/// map is dropped right after the page is projected. One exception is a page
/// that repeats an item (a playlist may legitimately list the same track twice,
/// and `/Items?ids=` can be handed the same id twice): there the entry is read
/// once per occurrence, so a repeated id keeps cloning and only unique ids move.
///
/// **Only safe where no reader of that id remains after this point.** For most
/// maps that is trivially true — they have exactly one read site, keyed by the
/// item's own id. `media_streams` and `media_attachments` are the exception and
/// need care. The `MediaSources` block reads both for the item's own source and
/// once more per version, keyed by the *version's* id, and `media_streams` is
/// read once more by the `MediaStreams` field, which reads the item's own
/// source instead when the DTO has one, and the map only otherwise. So:
/// - the `MediaSources` block may move the item's OWN entry, because the
///   `MediaStreams` field then reads the source it built, never the map. Keep
///   it that way: when that field read the map after the sources were built,
///   moving the entry here emptied `MediaStreams` on every `/Items/{id}`;
/// - it never moves a version's entry, which every page item whose group
///   reaches that version reads;
/// - either site moves an entry only when `repeated` also folds in
///   `Prefetched::alt_referenced`. Otherwise a page item that lists this id as
///   its version or primary is projected later and finds the entry gone.
fn take_or_clone<V: Clone>(map: &mut HashMap<Uuid, V>, id: &Uuid, repeated: bool) -> Option<V> {
    if repeated {
        map.get(id).cloned()
    } else {
        map.remove(id)
    }
}

/// Each item's provider id rows as the DTO's `ProviderIds` map.
fn provider_id_maps(
    rows: HashMap<Uuid, Vec<(String, String)>>,
) -> HashMap<Uuid, HashMap<String, String>> {
    rows.into_iter()
        .map(|(id, pairs)| (id, pairs.into_iter().collect()))
        .collect()
}

impl Prefetched {
    /// The clean lookup key for a display name, reusing the value the prefetch
    /// already computed for it.
    ///
    /// Same key as `get_clean_value(name)` in every case: the cache is filled
    /// from that exact function, and a name the prefetch never saw (an unpopulated
    /// `Prefetched`, or a name reached outside the collected fields) falls back
    /// to computing it. Never normalize differently here — the clean value is the
    /// join key against the stored `BaseItems.CleanName` (and the fallback's
    /// `ItemValues.CleanValue`) column, so a divergence silently empties or
    /// misdirects Genres/Studios/Artists.
    fn clean_key<'a>(&'a self, name: &str) -> std::borrow::Cow<'a, str> {
        self.clean_values.get(name).map_or_else(
            || std::borrow::Cow::Owned(crate::text_util::get_clean_value(name)),
            |clean| std::borrow::Cow::Borrowed(clean.as_str()),
        )
    }

    /// The `kind` by-name item id for an already-cleaned name, or `None` when the
    /// page's prefetch found none.
    fn lookup_clean(&self, kind: BaseItemKind, clean: &str) -> Option<Uuid> {
        self.by_name_ids.get(&kind)?.get(clean).copied()
    }

    /// A studio/genre id from the prefetched map. A name with no row takes the
    /// id its row is created with: Jellyfin's path-derived one with the
    /// identity wired, as upstream's `GetGenreId`/`GetMusicGenreId`/
    /// `GetStudioId` derive it (gl-1597). Without one, a `MusicGenre` takes
    /// the id derived from the bare name, and a `Genre`/`Studio` with neither
    /// a row nor a stored value row the nil id.
    fn by_name_id(&self, kind: BaseItemKind, name: &str) -> Uuid {
        self.lookup_clean(kind, &self.clean_key(name))
            .or_else(|| {
                self.by_name_identity
                    .as_ref()
                    .and_then(|ids| ids.id(kind, name))
            })
            .or_else(|| {
                (kind == BaseItemKind::MusicGenre)
                    .then(|| crate::item_type_lookup::derive_item_id(kind, name.trim()))
                    .flatten()
            })
            .unwrap_or_else(Uuid::nil)
    }
}
use crate::kinds;

/// The by-name kind an item's `GenreItems` link to: `MusicGenre` for a music
/// owner, `Genre` otherwise (C# `DtoService.GetGenreId`).
///
/// "Music owner" is the scanner's test (`ItemTypeLookup.MusicGenreTypes`, the
/// one that picks which row a genre gets), not C#'s `is IHasMusicGenres`. They
/// differ only for `AudioBook`, whose genres both trees store as `Genre` rows:
/// upstream links them to the `MusicGenre` id, which has a row only when a
/// music item carries the same genre; Ferrofin links them to their `Genre` row.
/// Jellyfin bug not ported.
fn genre_kind(item: &BaseItemEntity) -> BaseItemKind {
    if crate::item_type_lookup::MUSIC_GENRE_TYPES.contains(&item.type_.as_str()) {
        BaseItemKind::MusicGenre
    } else {
        BaseItemKind::Genre
    }
}

/// Parses a [`UserEntity`]'s stored `Guid` id into a [`Uuid`].
///
/// The id is a lookup key for this user's `UserData`/permissions. Degrading a
/// malformed one to the nil GUID would scope those reads to a user that does not
/// exist and return a `200` carrying *someone else's* answer — no favourites, no
/// resume position, `CanDelete: false` — so a corrupt row is an error instead.
fn parse_user_id(id: &str) -> Result<Uuid, ServiceError> {
    Uuid::parse_str(id)
        .map_err(|_| ServiceError::Backend("stored user id is not a guid".to_owned()))
}

/// Parses the row's stored `Guid` id into a [`Uuid`], or the nil UUID on a
/// malformed value.
///
/// The fallback is unreachable: `BaseItems.Id` is the table's primary key, and
/// every writer — Ferrofin's `guid_to_db` and Jellyfin's EF `Guid` conversion on
/// an adopted database — emits canonical hyphenated `Guid` text. It stays
/// infallible because this is the hottest call in the DTO projection (it also
/// keys the prefetch maps, so a fallible signature would have to decide "skip
/// the row" versus "fail the page" at fifteen call sites) — see the
/// `parse_user_id` sibling for the cases where the fallback *was* observable.
/// The DTO prefetch's [`VersionRowReader`](crate::video_versions::VersionRowReader):
/// a version's primary straight from the database, the versions through the
/// media-source manager's batch (the one the prefetch always used).
struct DtoVersionReader<'a> {
    db: &'a Database,
    media_sources: &'a dyn MediaSourceManager,
}

#[async_trait::async_trait]
impl crate::video_versions::VersionRowReader for DtoVersionReader<'_> {
    async fn rows_by_id(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError> {
        crate::video_versions::DbVersionReader(self.db)
            .rows_by_id(ids)
            .await
    }

    async fn rows_by_primary(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<BaseItemEntity>>, ServiceError> {
        self.media_sources.get_alternate_versions_batch(ids).await
    }

    async fn rows_by_primary_flagged(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<(BaseItemEntity, bool)>>, ServiceError> {
        self.media_sources
            .get_alternate_versions_batch_flagged(ids)
            .await
    }
}

fn row_id(item: &BaseItemEntity) -> Uuid {
    Uuid::parse_str(&item.id).unwrap_or_else(|_| Uuid::nil())
}

/// C# `BaseItem.GetEtag`: MD5 (Guid byte layout, `"N"` format) of the pipe-joined
/// etag values — the base list is just `DateLastSaved.Ticks` (100 ns units since
/// 0001-01-01; a never-saved row matches C#'s `DateTime.MinValue` = 0 ticks).
fn compute_etag(date_last_saved: Option<chrono::DateTime<chrono::Utc>>) -> String {
    use ferrofin_util::ticks::{TICKS_PER_SECOND, UNIX_EPOCH_TICKS};
    let ticks = date_last_saved.map_or(0, |d| {
        UNIX_EPOCH_TICKS
            + d.timestamp() * TICKS_PER_SECOND
            + i64::from(d.timestamp_subsec_nanos() / 100)
    });
    ferrofin_common::extensions::get_md5(&ticks.to_string())
        .simple()
        .to_string()
}

/// `DtoService.cs:443-456`'s own half of a recording in progress: it is a
/// `Recording`, not downloadable, with no run time yet, and an episode is
/// named by its series, its own name becoming the episode title. Its own
/// sources are `Placeholder`s, as `BaseItem.GetMediaSources` makes an active
/// recording's: it plays through the capture's source.
fn as_recording_in_progress(dto: &mut BaseItemDto) {
    for source in dto.media_sources.iter_mut().flatten() {
        source.type_ = ferrofin_model::dto::MediaSourceType::Placeholder;
    }
    dto.type_ = BaseItemKind::Recording;
    dto.can_download = Some(false);
    dto.run_time_ticks = None;
    if dto
        .series_name
        .as_deref()
        .is_some_and(|name| !name.is_empty())
    {
        dto.episode_title = dto.name.take();
        dto.name.clone_from(&dto.series_name);
    }
}

/// Copies a photo's EXIF fields out of the row's `Data` blob onto the DTO —
/// the read side of the scan's `Emby.Photos.PhotoProvider` port.
///
/// C# serializes the whole `Photo` object into `Data` and its `DtoService`
/// copies each property across; Ferrofin stores only the EXIF keys there (under
/// the same names) and reads them back here. Ungated by `ItemFields`, as the
/// C# assignments are.
fn attach_photo_exif(dto: &mut BaseItemDto, item: &BaseItemEntity) {
    use crate::item_data::{read_data_f64, read_data_i32, read_data_string};

    if dto.type_ != BaseItemKind::Photo {
        return;
    }
    let data = crate::item_data::parse_data(item.data.as_deref());
    if data.is_empty() {
        return;
    }
    dto.camera_make = read_data_string(&data, "CameraMake");
    dto.camera_model = read_data_string(&data, "CameraModel");
    dto.software = read_data_string(&data, "Software");
    dto.exposure_time = read_data_f64(&data, "ExposureTime");
    dto.focal_length = read_data_f64(&data, "FocalLength");
    dto.aperture = read_data_f64(&data, "Aperture");
    dto.shutter_speed = read_data_f64(&data, "ShutterSpeed");
    dto.latitude = read_data_f64(&data, "Latitude");
    dto.longitude = read_data_f64(&data, "Longitude");
    dto.altitude = read_data_f64(&data, "Altitude");
    dto.iso_speed_rating = read_data_i32(&data, "IsoSpeedRating");
    dto.image_orientation = read_data_string(&data, "Orientation")
        .as_deref()
        .and_then(image_orientation_from_name);
}

/// Sets a photo's `Album`/`AlbumId` from its parent album — C#
/// `SetPhotoProperties`, which reads `Photo.AlbumEntity` and leaves both unset
/// when the photo has no album.
fn attach_photo_album(dto: &mut BaseItemDto, item: &BaseItemEntity, names: &HashMap<Uuid, String>) {
    if dto.type_ != BaseItemKind::Photo {
        return;
    }
    let Some(album_id) = item
        .parent_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return;
    };
    if let Some(name) = names.get(&album_id) {
        dto.album = Some(name.clone());
        dto.album_id = Some(album_id);
    }
}

/// The `ImageOrientation` whose name matches `value` (the `Data` blob stores
/// the enum as its C# name, e.g. `"RightTop"`).
fn image_orientation_from_name(value: &str) -> Option<ferrofin_model::drawing::ImageOrientation> {
    use ferrofin_model::drawing::ImageOrientation as O;
    // Spelled out rather than derived from `Debug`: this is the wire contract,
    // and a `#[derive(Debug)]` on the model enum must not be able to silently
    // change what a client sees. It also allocates nothing per photo.
    Some(match value {
        v if v.eq_ignore_ascii_case("TopLeft") => O::TopLeft,
        v if v.eq_ignore_ascii_case("TopRight") => O::TopRight,
        v if v.eq_ignore_ascii_case("BottomRight") => O::BottomRight,
        v if v.eq_ignore_ascii_case("BottomLeft") => O::BottomLeft,
        v if v.eq_ignore_ascii_case("LeftTop") => O::LeftTop,
        v if v.eq_ignore_ascii_case("RightTop") => O::RightTop,
        v if v.eq_ignore_ascii_case("RightBottom") => O::RightBottom,
        v if v.eq_ignore_ascii_case("LeftBottom") => O::LeftBottom,
        _ => return None,
    })
}

/// The [`BaseItemKind`] of a row, defaulting to [`BaseItemKind::Folder`] for an
/// unrecognized stored `Type` (the conservative default used across the crate).
fn row_kind(item: &BaseItemEntity) -> BaseItemKind {
    kind_from_type_name(&item.type_).unwrap_or(BaseItemKind::Folder)
}

/// BaseItem.CanDownload and the Video/Audio/AudioBook/Book/Photo overrides.
/// The same predicate backs both the DTO and the download endpoint.
fn can_download_file(item: &BaseItemEntity, kind: BaseItemKind) -> bool {
    // Photo deliberately returns true upstream, even without a local path.
    if kind == BaseItemKind::Photo {
        return true;
    }
    if !item
        .path
        .as_deref()
        .is_some_and(|p| !p.is_empty() && crate::media_info_resolver::is_file_protocol(p))
    {
        return false;
    }
    if kinds::is_video(kind) {
        let data = crate::item_data::parse_data(item.data.as_deref());
        let video_type = data.get("VideoType");
        return !video_type.is_some_and(|value| {
            matches!(value.as_i64(), Some(2 | 3))
                || value.as_str().is_some_and(|v| {
                    v.eq_ignore_ascii_case("Dvd") || v.eq_ignore_ascii_case("BluRay")
                })
        });
    }
    matches!(
        kind,
        BaseItemKind::Audio | BaseItemKind::AudioBook | BaseItemKind::Book
    )
}

/// One source of `DtoService.NormalizeMediaSourceContainers`
/// (`DtoService.cs:467-505`): a list of probed containers becomes the file's
/// extension when it names it, else its first entry.
fn normalize_media_source_container(source: &mut ferrofin_model::dto::MediaSourceInfo) {
    let Some(containers) = source.container.as_deref().filter(|c| c.contains(',')) else {
        return;
    };
    let extension = source
        .path
        .as_deref()
        .and_then(|path| std::path::Path::new(path).extension()?.to_str())
        .filter(|ext| containers.split(',').any(|c| c.eq_ignore_ascii_case(ext)));
    let container = extension
        .or_else(|| containers.split(',').next())
        .map(str::to_owned);
    source.container = container;
}

/// Whether this kind is a Live TV channel (C# `item is LiveTvChannel`). Both
/// spellings appear because `kind_from_type_name` maps the stored type name to
/// `LiveTvChannel` while callers may hand a `TvChannel` row directly.
fn is_live_tv_channel(kind: BaseItemKind) -> bool {
    matches!(kind, BaseItemKind::LiveTvChannel | BaseItemKind::TvChannel)
}

/// `BaseItem.LocationType` for a row's stored `Path`.
///
/// Port of v10.11.8 `MediaBrowser.Controller/Entities/BaseItem.cs:319-336`
/// (master `:327-344`, identical) plus `ManagedFileSystem.IsPathFile`
/// (`:526-535`): no path at all is `Virtual`, a path carrying a URI scheme
/// other than `file://` is `Remote`, and everything else is `FileSystem`.
fn location_type_of(path: Option<&str>) -> LocationType {
    match path.filter(|p| !p.is_empty()) {
        None => LocationType::Virtual,
        Some(p) if p.contains("://") && !p.to_ascii_lowercase().starts_with("file://") => {
            LocationType::Remote
        }
        Some(_) => LocationType::FileSystem,
    }
}

/// Whether this kind is a Live TV programme (C# `item is LiveTvProgram`).
fn is_live_tv_program(kind: BaseItemKind) -> bool {
    matches!(
        kind,
        BaseItemKind::LiveTvProgram | BaseItemKind::TvProgram | BaseItemKind::Program
    )
}

/// The kind a client sees as the DTO's `Type` — C# `GetClientTypeName`, which
/// `LiveTvChannel`/`LiveTvProgram` override to `"TvChannel"`/`"Program"` and
/// `PlaylistsFolder` overrides to `"ManualPlaylistsFolder"`. Every other kind
/// passes through.
///
/// The playlists arm is why 10.11.8 ships no `ManualPlaylistsFolder` *class*
/// while every client sees that `Type`: the row is stored as
/// `Emby.Server.Implementations.Playlists.PlaylistsFolder` and only renamed on
/// the way out (`PlaylistsFolder.GetClientTypeName()`, v10.11.8
/// `Emby.Server.Implementations/Playlists/PlaylistsFolder.cs:50-55`).
fn client_kind(kind: BaseItemKind) -> BaseItemKind {
    match kind {
        BaseItemKind::LiveTvChannel => BaseItemKind::TvChannel,
        BaseItemKind::LiveTvProgram => BaseItemKind::Program,
        BaseItemKind::PlaylistsFolder => BaseItemKind::ManualPlaylistsFolder,
        other => other,
    }
}

/// The C# computed `BaseItem.IsFolder` property, ported: the DTO's and the
/// search hint's `IsFolder`, and the gate of the `AttachUserSpecificInfo`
/// folder branch. Pure by-name kinds (`Genre`/`MusicGenre`/`Studio`/`Person`/
/// `Year`) are `BaseItem` subclasses in C#, never folders. `MusicArtist` is the
/// one by-name kind that *is* a C# `Folder`, but overrides
/// `IsFolder => !IsAccessedByName`, and `IsAccessedByName => ParentId.IsEmpty()`
/// — so only a physically-parented artist folder counts as a folder here.
/// It is the stored column, forced false for the pure by-name kinds and for a
/// parentless artist, whatever that column says (earlier builds stored 1 on
/// by-name rows; migration 0043 repairs the column for the SQL that reads it).
pub(crate) fn runtime_is_folder(item: &BaseItemEntity) -> bool {
    if !item.is_folder {
        return false;
    }
    match row_kind(item) {
        BaseItemKind::Genre
        | BaseItemKind::MusicGenre
        | BaseItemKind::Studio
        | BaseItemKind::Person
        | BaseItemKind::Year => false,
        BaseItemKind::MusicArtist => item
            .parent_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok())
            .is_some_and(|p| !p.is_nil()),
        _ => true,
    }
}

/// A leaf's played numbers — `BaseItem.FillUserDataDtoValues` (v12.2
/// BaseItem.cs:2746-2767): a positive resume position over a known runtime
/// becomes `PlayedPercentage`.
pub(crate) fn fill_leaf_played_percentage(ud: &mut UserItemDataDto, run_time_ticks: Option<i64>) {
    if ud.playback_position_ticks > 0
        && let Some(runtime) = run_time_ticks.filter(|rt| *rt > 0)
    {
        ud.played_percentage = Some(percent_of_ticks(ud.playback_position_ticks, runtime));
    }
}

/// A folder's played numbers from its leaf counts — the `SupportsPlayedStatus`
/// half of `Folder.FillUserDataDtoValues` (v12.2 Folder.cs:2067-2081).
///
/// The played state is derived from the COUNTS, with no field gate (10.11.8
/// keyed it off the `RecursiveItemCount` DTO field, which is why a seasons
/// page without that field lost its `PlayedPercentage`):
///   `if (totalCount > 0) { PlayedPercentage = playedCount / (double)totalCount * 100;
///    Played = playedCount >= totalCount; } else { Played = true; }`
pub(crate) fn fill_folder_played(
    ud: &mut UserItemDataDto,
    c: ferrofin_traits::persistence::PlayedAndTotal,
) {
    ud.unplayed_item_count = Some(c.total - c.played);
    if c.total > 0 {
        ud.played_percentage = Some(f64::from(c.played) / f64::from(c.total) * 100.0);
        ud.played = c.played >= c.total;
    } else {
        ud.played = true;
    }
}

/// `100 × (position ÷ runtime)` in C#'s order — divide, then scale
/// (`pct = PlaybackPositionTicks / (double)RunTimeTicks; 100 * pct`) — so the
/// double is the one Jellyfin reports to the last digit (both counts are tick
/// magnitudes well inside `f64`'s 2^53 integer range, so the casts are exact).
#[allow(clippy::cast_precision_loss)]
fn percent_of_ticks(position: i64, runtime: i64) -> f64 {
    100.0 * (position as f64 / runtime as f64)
}

/// Sets `ChildCount` on a folder DTO from the prefetched per-folder counts
/// ([`FerrofinDtoService::child_count_batch`]).
///
/// Port of the `AttachUserSpecificInfo` ChildCount attach + `GetChildCount`
/// (v12.2 `DtoService.cs:653-656,797-810`): only folders get a count, and an
/// already-set value is kept (`??=`). Libraries and views are counted too, since
/// 12.1 (jellyfin/jellyfin#17881), where 12.0 returned a random 1..10.
fn attach_child_count(dto: &mut BaseItemDto, item: &BaseItemEntity, counts: &HashMap<Uuid, i32>) {
    if dto.child_count.is_some() || !item.is_folder {
        return;
    }
    dto.child_count = Some(counts.get(&row_id(item)).copied().unwrap_or(0));
}

/// A view's `DisplayParentId`, else its `ParentId`, when set: the folder
/// `UserView.GetItemsInternal` browses and `GetChildCountSourceIds` follows.
fn view_parent_id(view: &BaseItemEntity) -> Option<Uuid> {
    crate::item_data::parse_data(view.data.as_deref())
        .get("DisplayParentId")
        .and_then(serde_json::Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
        .or_else(|| {
            view.parent_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                .filter(|id| !id.is_nil())
        })
}

/// `UserView.EnableOriginalFolder` (`UserView.cs:29-37,182-185`): the view
/// types that show a library's own folder tree. A view of one of these, or of
/// `movies`/`tvshows`, that stands for one library counts that library's
/// children; any other view counts its own browse.
fn enables_original_folder(view_type: Option<&str>) -> bool {
    matches!(
        view_type,
        Some("books" | "musicvideos" | "homevideos" | "photos" | "music" | "boxsets")
    )
}

/// The `CollectionType` of an `IHasCollectionType` row (`DtoService`
/// AttachBasicFields, DtoService.cs:1061-1064), or `None` for every other kind.
///
/// The three implementors Ferrofin models:
/// - `CollectionFolder` (CollectionFolder.cs:32) — the library's own type,
///   persisted in the row's `Data` blob as `CollectionType`, the same place
///   `ItemRepository::collection_type_of` and a real Jellyfin database keep it;
/// - `UserView` (UserView.cs:58, `CollectionType => ViewType`) — its `ViewType`,
///   persisted in `Data` as `ViewType`;
/// - `PlaylistsFolder`/`ManualPlaylistsFolder` (PlaylistsFolder.cs:29) — the
///   constant `playlists`, a property on the type with nothing stored.
///
/// The stored value binds as Jellyfin binds it ([`CollectionType::from_item_data`]);
/// one that does not bind, or none, leaves the field unset, exactly as a C# null.
pub(crate) fn collection_type_of(
    item: &BaseItemEntity,
    kind: BaseItemKind,
) -> Option<CollectionType> {
    let key = match kind {
        BaseItemKind::ManualPlaylistsFolder | BaseItemKind::PlaylistsFolder => {
            return Some(CollectionType::playlists);
        }
        BaseItemKind::CollectionFolder => "CollectionType",
        BaseItemKind::UserView => "ViewType",
        _ => return None,
    };
    CollectionType::from_item_data(item.data.as_deref(), key)
}

/// Splits a stored pipe-delimited multi-value column into a list, dropping
/// empties. Jellyfin joins `Genres`/`Studios`/`Artists`/… with `|`.
pub(crate) fn split_multi(stored: Option<&str>) -> Vec<String> {
    split_multi_str(stored).map(str::to_owned).collect()
}

/// [`split_multi`] without the allocation: the same segments, borrowed from the
/// stored column. Used where the names are only read (the page's value-id
/// prefetch), which is most of the calls — a 50-item page splits four columns
/// per item and threw away a `String` per segment.
fn split_multi_str(stored: Option<&str>) -> impl Iterator<Item = &str> {
    stored
        .into_iter()
        .flat_map(|s| s.split('|').filter(|p| !p.is_empty()))
}

/// Parses a stored `MediaType` string into the enum, defaulting to
/// [`MediaType::Unknown`].
pub(crate) fn parse_media_type(stored: Option<&str>) -> MediaType {
    match stored {
        Some("Video") => MediaType::Video,
        Some("Audio") => MediaType::Audio,
        Some("Photo") => MediaType::Photo,
        Some("Book") => MediaType::Book,
        _ => MediaType::Unknown,
    }
}

/// Maps a stored `ExtraType` discriminant onto the enum, or `None` for a value
/// with no corresponding extra type (the `0`/`Unknown` sentinel and any
/// out-of-range discriminant).
pub(crate) fn extra_type_from_disc(disc: i32) -> Option<ExtraType> {
    Some(match disc {
        1 => ExtraType::Clip,
        2 => ExtraType::Trailer,
        3 => ExtraType::BehindTheScenes,
        4 => ExtraType::DeletedScene,
        5 => ExtraType::Interview,
        6 => ExtraType::Scene,
        7 => ExtraType::Sample,
        8 => ExtraType::ThemeSong,
        9 => ExtraType::ThemeVideo,
        10 => ExtraType::Featurette,
        11 => ExtraType::Short,
        _ => return None,
    })
}

// ---- Inherited / parent images: the rows the walk needs -------------------

/// A row as the inherited-images walk sees it — the narrow projection of a
/// parent (`Database::image_parent_rows`) or of a page item itself, so a
/// parent that is also on the page resolves without a read.
#[derive(Debug, Clone)]
struct ImageParent {
    /// The row's kind.
    kind: BaseItemKind,
    /// `ParentId`.
    parent_id: Option<Uuid>,
    /// `OwnerId` — `BaseItem.GetOwner()`.
    owner_id: Option<Uuid>,
    /// `SeriesId` — a season's display parent.
    series_id: Option<Uuid>,
    /// `SeasonId` — an episode's display parent.
    season_id: Option<Uuid>,
    /// `AlbumArtists.FirstOrDefault()` — the name a `MusicAlbum` resolves its
    /// artist by when no `MusicArtist` folder is above it.
    album_artist: Option<String>,
    /// `Path` — what `GetCollectionFolders` matches the library on.
    path: Option<String>,
    /// `LUFS` — behind `AlbumNormalizationGain`.
    lufs: Option<f64>,
    /// `NormalizationGain` — behind `AlbumNormalizationGain`.
    normalization_gain: Option<f64>,
}

/// Parses a stored id column, treating the nil GUID as absent (C#
/// `Guid.Empty` → `GetItemById` is never called).
fn stored_id(value: Option<&str>) -> Option<Uuid> {
    value
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| !id.is_nil())
}

impl ImageParent {
    /// The narrow row, its path expanded as `BaseItemMapper.Map` reads it: a
    /// parent's image tags hash it ([`FerrofinDtoService::image_tag`]).
    fn from_row(row: &ferrofin_db::ImageParentRow, paths: &VirtualPathExpander) -> Self {
        Self {
            kind: kind_from_type_name(&row.type_).unwrap_or(BaseItemKind::Folder),
            parent_id: stored_id(row.parent_id.as_deref()),
            owner_id: stored_id(row.owner_id.as_deref()),
            series_id: stored_id(row.series_id.as_deref()),
            season_id: stored_id(row.season_id.as_deref()),
            album_artist: split_multi_str(row.album_artists.as_deref())
                .next()
                .map(str::to_owned),
            path: row
                .path
                .as_deref()
                .map(|path| paths.expand_cow(path).into_owned()),
            lufs: row.lufs,
            normalization_gain: row.normalization_gain,
        }
    }

    /// [`Self::from_row`] for a page row.
    fn from_entity(item: &BaseItemEntity, paths: &VirtualPathExpander) -> Self {
        Self {
            kind: row_kind(item),
            parent_id: stored_id(item.parent_id.as_deref()),
            owner_id: stored_id(item.owner_id.as_deref()),
            series_id: stored_id(item.series_id.as_deref()),
            season_id: stored_id(item.season_id.as_deref()),
            album_artist: split_multi_str(item.album_artists.as_deref())
                .next()
                .map(str::to_owned),
            path: item
                .path
                .as_deref()
                .map(|path| paths.expand_cow(path).into_owned()),
            lufs: item.lufs,
            normalization_gain: item.normalization_gain,
        }
    }

    /// A `CollectionFolder` reached through the `GetCollectionFolders`
    /// fallback — never walked further (it does not inherit), so only its
    /// kind and path matter.
    fn collection_folder(path: Option<String>) -> Self {
        Self {
            kind: BaseItemKind::CollectionFolder,
            parent_id: None,
            owner_id: None,
            series_id: None,
            season_id: None,
            album_artist: None,
            path,
            lufs: None,
            normalization_gain: None,
        }
    }

    /// `BaseItem.DisplayParentId` (`Episode.cs:65`, `Season.cs:43`,
    /// `BaseItem.cs:564`).
    fn display_parent_id(&self) -> Option<Uuid> {
        match self.kind {
            BaseItemKind::Episode => self.season_id,
            BaseItemKind::Season => self.series_id,
            _ => self.parent_id,
        }
    }

    /// The ids `DisplayParent ?? GetOwner() ?? GetParent()` tries, in order.
    fn candidates(&self) -> [Option<Uuid>; 3] {
        [self.display_parent_id(), self.owner_id, self.parent_id]
    }
}

/// One row of a `GetCollectionFolders` walk
/// ([`FerrofinDtoService::libraries_of`]).
struct LibraryHop {
    kind: BaseItemKind,
    parent: Option<Uuid>,
    owner: Option<Uuid>,
    path: Option<String>,
}

impl LibraryHop {
    fn from_entity(item: &BaseItemEntity) -> Self {
        Self {
            kind: row_kind(item),
            parent: stored_id(item.parent_id.as_deref()),
            owner: stored_id(item.owner_id.as_deref()),
            path: item.path.clone(),
        }
    }

    fn from_row(row: ferrofin_db::ImageParentRow) -> Self {
        Self {
            kind: kind_from_type_name(&row.type_).unwrap_or(BaseItemKind::Folder),
            parent: stored_id(row.parent_id.as_deref()),
            owner: stored_id(row.owner_id.as_deref()),
            path: row.path,
        }
    }

    /// The row the walk steps onto next, or `None` where it ends: upstream
    /// stops when the parent is the `AggregateFolder`, and steps to the
    /// owner when there is no parent. `GetParent()` is the parent ROW, so a
    /// dangling `ParentId` reads as no parent.
    fn next(&self, rows: &HashMap<Uuid, Self>) -> Option<Uuid> {
        match self.parent.filter(|p| rows.contains_key(p)) {
            Some(parent)
                if rows
                    .get(&parent)
                    .is_some_and(|p| p.kind == BaseItemKind::AggregateFolder) =>
            {
                None
            }
            Some(parent) => Some(parent),
            None => self.owner.filter(|o| rows.contains_key(o)),
        }
    }
}

/// A `CollectionFolder` as `LibraryManager.GetCollectionFoldersInternal`
/// matches it: on its own `Path` or on the `PhysicalLocationsList` its `Data`
/// blob carries (both `OrdinalIgnoreCase`).
#[derive(Debug, Clone)]
struct CollectionFolderLocations {
    id: Uuid,
    path: Option<String>,
    physical_locations: Vec<String>,
}

impl CollectionFolderLocations {
    fn matches(&self, path: &str) -> bool {
        self.path
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(path))
            || self
                .physical_locations
                .iter()
                .any(|loc| loc.eq_ignore_ascii_case(path))
    }
}

/// Everything the projection reads about a page's parents: the narrow rows,
/// the per-item walk order, and the album a track belongs to.
#[derive(Default)]
struct ImageParentGraph {
    /// Narrow rows of every hop (page items included, keyed by their own id).
    rows: HashMap<Uuid, ImageParent>,
    /// Per page item that inherits images: the parents
    /// `DtoService.AddInheritedImages` would visit, in order — hop 0 first,
    /// each next one `GetImageDisplayParent(previous)`, ending after the first
    /// parent that does not `SupportsInheritedParentImages`.
    chains: HashMap<Uuid, Vec<Uuid>>,
    /// Per Audio page item: `Audio.AlbumEntity` (`FindParent<MusicAlbum>()`).
    album_of_audio: HashMap<Uuid, Uuid>,
    /// Per playlists `UserView` page item: its `DisplayParentId` row, when it
    /// exists — the parent whose Primary image the view shows.
    playlists_view_parent: HashMap<Uuid, Uuid>,
    /// Every parent id whose images the projection reads.
    image_ids: Vec<Uuid>,
}

/// The kinds `GetImageDisplayParent` never falls back to a collection folder
/// for (`originalItem is not UserRootFolder/UserView/AggregateFolder/
/// ICollectionFolder/Channel`, DtoService.cs:1594).
fn never_falls_back_to_collection_folder(kind: BaseItemKind) -> bool {
    matches!(
        kind,
        BaseItemKind::UserRootFolder
            | BaseItemKind::UserView
            | BaseItemKind::AggregateFolder
            | BaseItemKind::CollectionFolder
            | BaseItemKind::BasePluginFolder
            | BaseItemKind::PlaylistsFolder
            | BaseItemKind::ManualPlaylistsFolder
            | BaseItemKind::Channel
    )
}

/// The deepest ancestor chain the walk follows before giving up.
///
/// Upstream has no such cap; this one exists because a `ParentId` cycle is
/// data, not a bug we can rule out, and an uncapped walk would hang on one.
/// The bound is generous rather than tight: the deepest chain in a real
/// Jellyfin-scanned library measures 4 hops (track → album → artist → library),
/// each hop is one already-batched query, and reaching the cap costs an item
/// its inherited backdrop and logo with nothing on screen to explain why —
/// so the failure is worth being far away from. `chain_for` logs when the cap
/// is actually reached, which is the only way that silence gets broken.
const MAX_IMAGE_PARENT_DEPTH: usize = 16;

impl ImageParentGraph {
    /// The expanded `Path` of a row the prefetch read, the one its image tags
    /// hash; `None` for a path-less or unread row.
    fn path_of(&self, id: Uuid) -> Option<&str> {
        self.rows.get(&id)?.path.as_deref()
    }

    /// `LibraryManager.GetCollectionFolders(item)` (:2757-2802): walk `item`
    /// up through `GetParent()` (`GetOwner()` when there is none) until the
    /// next parent is the `AggregateFolder`, then match the user-root
    /// children on that top folder's path.
    fn collection_folder_of(
        &self,
        original: Uuid,
        folders: &[CollectionFolderLocations],
    ) -> Option<Uuid> {
        let mut item = original;
        for _ in 0..MAX_IMAGE_PARENT_DEPTH {
            let row = self.rows.get(&item)?;
            match row.parent_id.filter(|p| self.rows.contains_key(p)) {
                Some(parent)
                    if self
                        .rows
                        .get(&parent)
                        .is_some_and(|p| p.kind == BaseItemKind::AggregateFolder) =>
                {
                    break;
                }
                Some(parent) => item = parent,
                None => match row.owner_id.filter(|o| self.rows.contains_key(o)) {
                    Some(owner) => item = owner,
                    None => break,
                },
            }
        }
        let path = self.rows.get(&item)?.path.as_deref()?;
        folders.iter().find(|f| f.matches(path)).map(|f| f.id)
    }

    /// `DtoService.GetImageDisplayParent(currentItem, originalItem)`
    /// (:1581-1600): a `MusicAlbum`'s artist first (a `MusicArtist` among its
    /// parents, else the album artist by name), then `DisplayParent ??
    /// GetOwner() ?? GetParent()` — each "exists" only when its row does —
    /// and, with nothing found, the original item's collection folder.
    ///
    /// `folders` is `None` while the collection folders have not been read;
    /// a walk that would need them reports so through `needs_folders`.
    fn image_display_parent(
        &self,
        current: Uuid,
        original: Uuid,
        artist_ids_by_name: &HashMap<String, Uuid>,
        folders: Option<&[CollectionFolderLocations]>,
        needs_folders: &mut bool,
    ) -> Option<Uuid> {
        let row = self.rows.get(&current)?;
        if row.kind == BaseItemKind::MusicAlbum {
            // `GetParents()` — the whole ancestor chain — for a `MusicArtist`.
            let mut parent = row.parent_id;
            for _ in 0..MAX_IMAGE_PARENT_DEPTH {
                let Some(id) = parent else { break };
                let Some(p) = self.rows.get(&id) else { break };
                if p.kind == BaseItemKind::MusicArtist {
                    return Some(id);
                }
                parent = p.parent_id;
            }
            if let Some(artist) = row
                .album_artist
                .as_deref()
                .and_then(|name| artist_ids_by_name.get(name))
            {
                return Some(*artist);
            }
        }
        let parent = row
            .candidates()
            .into_iter()
            .flatten()
            .find(|id| self.rows.contains_key(id));
        if parent.is_some() {
            return parent;
        }
        let original_kind = self.rows.get(&original).map(|r| r.kind)?;
        if never_falls_back_to_collection_folder(original_kind) {
            return None;
        }
        if let Some(folders) = folders {
            self.collection_folder_of(original, folders)
        } else {
            *needs_folders = true;
            None
        }
    }

    /// The walk of `AddInheritedImages` (:1655-1720) for one page item, as
    /// the ordered parents it visits: `GetImageDisplayParent(item) ?? owner`
    /// for the first hop, `GetImageDisplayParent(parent)` after each, and no
    /// hop past a parent that does not `SupportsInheritedParentImages`.
    fn chain_for(
        &self,
        root: Uuid,
        owner: Option<Uuid>,
        artist_ids_by_name: &HashMap<String, Uuid>,
        folders: Option<&[CollectionFolderLocations]>,
        needs_folders: &mut bool,
    ) -> Vec<Uuid> {
        let mut chain = Vec::new();
        let mut current = root;
        for hop in 0..MAX_IMAGE_PARENT_DEPTH {
            let mut next = self.image_display_parent(
                current,
                root,
                artist_ids_by_name,
                folders,
                needs_folders,
            );
            if hop == 0 {
                next = next.or_else(|| owner.filter(|o| self.rows.contains_key(o)));
            }
            let Some(next) = next else { break };
            chain.push(next);
            if !self
                .rows
                .get(&next)
                .is_some_and(|r| kinds::supports_inherited_parent_images(r.kind))
            {
                break;
            }
            current = next;
        }
        if chain.len() >= MAX_IMAGE_PARENT_DEPTH {
            // Either a library nested deeper than any real one, or a ParentId
            // cycle. Both lose inherited images silently otherwise.
            tracing::warn!(
                item_id = %root,
                depth = MAX_IMAGE_PARENT_DEPTH,
                "inherited-image walk hit its depth cap; parent images may be missing"
            );
        }
        chain
    }

    /// The parents whose images the projection reads: every hop of every
    /// chain, the series/season of every episode and season, the album of
    /// every track, and the playlists view's display parent — deduplicated
    /// and limited to rows that exist.
    fn image_ids_for(&self, items: &[BaseItemEntity]) -> Vec<Uuid> {
        let mut image_ids: Vec<Uuid> = self.chains.values().flatten().copied().collect();
        for item in items {
            let Some(row) = self.rows.get(&row_id(item)) else {
                continue;
            };
            match row.kind {
                BaseItemKind::Episode => {
                    image_ids.extend(row.season_id);
                    image_ids.extend(row.series_id);
                }
                BaseItemKind::Season => image_ids.extend(row.series_id),
                _ => {}
            }
        }
        image_ids.extend(self.album_of_audio.values().copied());
        image_ids.extend(self.playlists_view_parent.values().copied());
        image_ids.sort_unstable();
        image_ids.dedup();
        image_ids.retain(|id| self.rows.contains_key(id));
        image_ids
    }

    /// `Audio.AlbumEntity` — `FindParent<MusicAlbum>()`: the first
    /// `MusicAlbum` up the `ParentId` chain.
    fn album_of(&self, audio: Uuid) -> Option<Uuid> {
        let mut parent = self.rows.get(&audio)?.parent_id;
        for _ in 0..MAX_IMAGE_PARENT_DEPTH {
            let id = parent?;
            let row = self.rows.get(&id)?;
            if row.kind == BaseItemKind::MusicAlbum {
                return Some(id);
            }
            parent = row.parent_id;
        }
        None
    }

    /// `Episode.Series` / `Season.Series`: the `SeriesId` row when it is a
    /// series, else `FindParent<Series>()` up the parent chain.
    fn series_of(&self, item: Uuid) -> Option<Uuid> {
        self.typed_relative(item, |r| r.series_id, BaseItemKind::Series)
    }

    /// `Episode.Season`: the `SeasonId` row when it is a season, else
    /// `FindParent<Season>()` up the parent chain.
    fn season_of(&self, item: Uuid) -> Option<Uuid> {
        self.typed_relative(item, |r| r.season_id, BaseItemKind::Season)
    }

    fn typed_relative(
        &self,
        item: Uuid,
        stored: impl Fn(&ImageParent) -> Option<Uuid>,
        kind: BaseItemKind,
    ) -> Option<Uuid> {
        let row = self.rows.get(&item)?;
        if let Some(id) = stored(row)
            && self.rows.get(&id).is_some_and(|r| r.kind == kind)
        {
            return Some(id);
        }
        let mut parent = row.parent_id;
        for _ in 0..MAX_IMAGE_PARENT_DEPTH {
            let id = parent?;
            let p = self.rows.get(&id)?;
            if p.kind == kind {
                return Some(id);
            }
            parent = p.parent_id;
        }
        None
    }
}

/// The `DisplayParentId` a `UserView` carries in its `Data` blob, when the
/// view is the playlists view (`UserView { ViewType: CollectionType.playlists }`).
fn playlists_view_display_parent(item: &BaseItemEntity) -> Option<Uuid> {
    let data = crate::item_data::parse_data(item.data.as_deref());
    if data
        .get("ViewType")
        .and_then(CollectionType::from_data_member)
        != Some(CollectionType::playlists)
    {
        return None;
    }
    stored_id(crate::item_data::read_data_string(&data, "DisplayParentId").as_deref())
}

/// The concrete DTO-projection service.
#[derive(Clone)]
pub struct FerrofinDtoService {
    db: Database,
    server_id: String,
    library: Arc<dyn LibraryManager>,
    user_data: Arc<dyn UserDataManager>,
    item_counts: Arc<dyn ItemCountService>,
    image_processor: Arc<dyn ImageProcessor>,
    media_sources: Arc<dyn MediaSourceManager>,
    chapters: Arc<dyn ChapterManager>,
    trickplay: Arc<dyn TrickplayManager>,
    /// Expands `%MetadataPath%`/`%AppDataPath%` in adopted image rows (see
    /// [`FerrofinDtoService::with_virtual_paths`]).
    virtual_paths: VirtualPathExpander,
    /// The internal metadata directory, the only place a Live TV item's image
    /// file is opened from ([`primary_image_aspect_ratio`]).
    metadata_root: Option<DirectoryPath>,
    /// How a genre, music genre or studio row's id derives
    /// ([`FerrofinDtoService::with_by_name_identity`]).
    by_name_identity: Option<crate::item_type_lookup::ByNameIdentity>,
    /// The MusicBrainz root the "Links" row points music items at — the
    /// configured mirror, as C# uses `Plugin.Instance.Configuration.Server`.
    musicbrainz_server: String,
    /// The Live TV manager that finishes a channel's DTO.
    ///
    /// Upstream's `DtoService` holds `Lazy<ILiveTvManager> LivetvManager` for
    /// exactly this and for exactly this reason: the Live TV manager needs the
    /// DTO service, so one of the two references has to be resolved late.
    /// `Arc<OnceLock<_>>` rather than a plain `OnceLock` because this service
    /// is `Clone` and the composition root wires the seam after the clones
    /// exist — every copy must see the value once it lands.
    live_tv: Arc<OnceLock<Arc<dyn ferrofin_traits::stubs::LiveTvManager>>>,
    /// What plugins put on item pages, their links in the "Links" row, and what
    /// they hide there.
    page_rules: Option<Arc<dyn PageRuleStore>>,
    /// The server configuration whose `PathSubstitutions` the `Path` field and
    /// the static media sources go through (`DtoService.GetMappedPath`).
    /// Without it, paths are served as stored.
    configuration: Option<Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>>,
}

impl std::fmt::Debug for FerrofinDtoService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinDtoService")
            .field("server_id", &self.server_id)
            .finish_non_exhaustive()
    }
}

impl FerrofinDtoService {
    /// Creates the DTO service over its database handle and injected siblings.
    ///
    /// `server_id` is the app host's `SystemId` (stamped onto every DTO's
    /// `ServerId`); the composition root supplies it.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Database,
        server_id: String,
        library: Arc<dyn LibraryManager>,
        user_data: Arc<dyn UserDataManager>,
        item_counts: Arc<dyn ItemCountService>,
        image_processor: Arc<dyn ImageProcessor>,
        media_sources: Arc<dyn MediaSourceManager>,
        chapters: Arc<dyn ChapterManager>,
        trickplay: Arc<dyn TrickplayManager>,
    ) -> Self {
        Self {
            db,
            server_id,
            library,
            user_data,
            item_counts,
            image_processor,
            media_sources,
            chapters,
            trickplay,
            virtual_paths: VirtualPathExpander::identity(),
            metadata_root: None,
            by_name_identity: None,
            musicbrainz_server: ferrofin_providers::musicbrainz::DEFAULT_BASE_URL.to_owned(),
            live_tv: Arc::new(OnceLock::new()),
            page_rules: None,
            configuration: None,
        }
    }

    /// Installs what plugins put on item pages and hide there. Called once by
    /// the composition root; without it the links are the built-in ones and
    /// nothing is hidden.
    #[must_use]
    pub fn with_page_rules(mut self, page_rules: Arc<dyn PageRuleStore>) -> Self {
        self.page_rules = Some(page_rules);
        self
    }

    /// Installs the internal metadata directory, the only place a Live TV
    /// item's image file is opened from. Called once by the composition root;
    /// without it no such file is opened.
    #[must_use]
    pub fn with_metadata_root(mut self, metadata_root: impl Into<DirectoryPath>) -> Self {
        self.metadata_root = Some(metadata_root.into());
        self
    }

    /// Installs the server configuration whose `PathSubstitutions` map the
    /// `Path` field and the media sources' paths. Called once by the
    /// composition root.
    #[must_use]
    pub fn with_configuration(
        mut self,
        configuration: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    ) -> Self {
        self.configuration = Some(configuration);
        self
    }

    /// Attaches the Live TV manager whose `AddChannelInfo` finishes a channel
    /// DTO (C# `DtoService.LivetvManager`). A second call is ignored.
    ///
    /// Without it a channel projects as an ordinary item: no `Number`, no
    /// `ChannelNumber`, no `ChannelType`, no `CurrentProgram`.
    pub fn set_live_tv(&self, live_tv: Arc<dyn ferrofin_traits::stubs::LiveTvManager>) {
        let _ = self.live_tv.set(live_tv);
    }

    /// Installs the server's [`VirtualPathExpander`], so the image rows this
    /// service reads for tags, blurhashes and sizes resolve the same files the
    /// image endpoints serve. Called once by the composition root.
    #[must_use]
    pub fn with_virtual_paths(mut self, virtual_paths: VirtualPathExpander) -> Self {
        self.virtual_paths = virtual_paths;
        self
    }

    /// Installs how genre, music genre and studio rows take their ids
    /// (gl-1597), so a `GenreItems`/`Studios` link to a name with no row yet
    /// carries the id its row is created with. Called once by the composition
    /// root; [`None`] keeps the `ItemValues` id fallback.
    #[must_use]
    pub fn with_by_name_identity(
        mut self,
        identity: Option<crate::item_type_lookup::ByNameIdentity>,
    ) -> Self {
        self.by_name_identity = identity;
        self
    }

    /// Points the music "Links" row at a configured MusicBrainz mirror. Empty
    /// (or unset) keeps the canonical `https://musicbrainz.org`.
    #[must_use]
    pub fn with_musicbrainz_server(mut self, server: &str) -> Self {
        let server = server.trim().trim_end_matches('/');
        if !server.is_empty() {
            self.musicbrainz_server = server.to_owned();
        }
        self
    }

    /// All image rows for `item_ids` in one query per chunk, keyed by item id,
    /// each item's ordered by type then by insertion order (`rowid`), the order
    /// the image routes address them.
    ///
    /// A per-item read is an N+1 that dominates list-endpoint latency under
    /// concurrent load; list callers prefetch through this instead.
    async fn load_images_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<ItemImageInfo>>, ServiceError> {
        let mut map: HashMap<Uuid, Vec<ItemImageInfo>> = HashMap::with_capacity(item_ids.len());
        for chunk in ferrofin_db::padded_in_chunks(item_ids, self.db.backend().list_max()) {
            let placeholders = ferrofin_db::numbered_placeholders(1..=chunk.len());
            let mut query = sql::query_as::<BaseItemImageInfoEntity>(sql::AssertSqlSafe(
                crate::item_repository::images_of_items_sql(&placeholders),
            ));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            let rows = query.fetch_all(self.db.pool()).await.map_err(db_err)?;
            for row in rows {
                if let Ok(item_id) = Uuid::parse_str(&row.item_id) {
                    map.entry(item_id).or_default().push(
                        crate::item_repository::image_info_from_row(row, &self.virtual_paths),
                    );
                }
            }
        }
        Ok(map)
    }

    /// Hop by hop: reads the rows `wanted` names, then the parents of every
    /// row that can itself inherit (a `Series`, `MusicArtist` or
    /// `CollectionFolder` ends its chain; a plain `Folder`, `Season` or
    /// `MusicAlbum` continues it — which also carries the
    /// `FindParent<MusicAlbum>` and `MusicAlbum → MusicArtist` searches up the
    /// tree). A wanted id with no row stays absent: every reader treats a
    /// missing row as C#'s `GetItemById` returning null.
    ///
    /// With no walk to run (`walk_may_run` false — no Logo/Thumb limit) only
    /// the `FindParent` searches need the chain, and those pass through plain
    /// `Folder` rows alone: a track's album, an episode's season/series are
    /// hop 0, and nothing above a `Season`/`MusicAlbum` is read.
    async fn fetch_image_parent_rows(
        &self,
        graph: &mut ImageParentGraph,
        mut wanted: Vec<Uuid>,
        walk_may_run: bool,
    ) -> Result<(), ServiceError> {
        for _ in 0..MAX_IMAGE_PARENT_DEPTH {
            wanted.sort_unstable();
            wanted.dedup();
            wanted.retain(|id| !graph.rows.contains_key(id));
            if wanted.is_empty() {
                break;
            }
            let stored: Vec<String> = wanted.iter().copied().map(guid_to_db).collect();
            let fetched = self.db.image_parent_rows(&stored).await?;
            let mut next: Vec<Uuid> = Vec::new();
            for fetched_row in &fetched {
                let Ok(id) = Uuid::parse_str(&fetched_row.id) else {
                    continue;
                };
                let row = ImageParent::from_row(fetched_row, &self.virtual_paths);
                let continues = kinds::supports_inherited_parent_images(row.kind)
                    && (walk_may_run || row.kind == BaseItemKind::Folder);
                if continues {
                    next.extend(row.candidates().into_iter().flatten());
                }
                graph.rows.insert(id, row);
            }
            wanted = next;
        }
        Ok(())
    }

    /// `MusicAlbum.GetMusicArtist`'s by-name arm: the album artist of every
    /// `MusicAlbum` in the graph resolved to its by-name `MusicArtist` row
    /// (which joins the graph — it is a terminal hop, so nothing above it is
    /// read), keyed by the name as stored on the album.
    async fn resolve_album_artists(
        &self,
        graph: &mut ImageParentGraph,
    ) -> Result<HashMap<String, Uuid>, ServiceError> {
        let mut artist_names: Vec<String> = graph
            .rows
            .values()
            .filter(|r| r.kind == BaseItemKind::MusicAlbum)
            .filter_map(|r| r.album_artist.clone())
            .collect();
        artist_names.sort_unstable();
        artist_names.dedup();
        let mut artist_ids_by_name: HashMap<String, Uuid> = HashMap::new();
        if artist_names.is_empty() {
            return Ok(artist_ids_by_name);
        }
        let resolved = self
            .library
            .get_named_item_ids(BaseItemKind::MusicArtist, &artist_names)
            .await?;
        let artist_ids: Vec<String> = artist_names
            .iter()
            .zip(resolved)
            .filter_map(|(name, id)| {
                let id = id?;
                artist_ids_by_name.insert(name.clone(), id);
                Some(guid_to_db(id))
            })
            .collect();
        if !artist_ids.is_empty() {
            for fetched_row in self.db.image_parent_rows(&artist_ids).await? {
                if let Ok(id) = Uuid::parse_str(&fetched_row.id) {
                    graph
                        .rows
                        .insert(id, ImageParent::from_row(&fetched_row, &self.virtual_paths));
                }
            }
        }
        Ok(artist_ids_by_name)
    }

    /// Every `CollectionFolder` with the locations it stands for — the
    /// candidate set of `LibraryManager.GetCollectionFolders`.
    /// Every `CollectionFolder` with the paths `GetCollectionFoldersInternal`
    /// matches on. Read per page, and only when a walk runs out of parents
    /// (`needs_folders`) — on an adopted Jellyfin DB that is the common shape.
    /// The rows and their stored locations come from the library set the
    /// visibility check caches (`ferrofin_db::row_cache`) when one is live: the
    /// library mutation hooks that keep it current are what a cache here needs,
    /// since a stale one would show the wrong inherited images. With none
    /// cached the rows are read and parsed.
    async fn collection_folder_locations(
        &self,
    ) -> Result<Vec<CollectionFolderLocations>, ServiceError> {
        let Some(type_name) =
            crate::item_type_lookup::stored_type_name(BaseItemKind::CollectionFolder)
        else {
            return Ok(Vec::new());
        };
        // The visibility check's cached library set (`ferrofin_db::row_cache`), when one is live:
        // the same rows, kept current by the library mutation hooks, their locations parsed.
        // `rating_libraries` gives every row an entry, an empty one for a library with no list.
        if let Some(set) = self.db.cached_libraries() {
            return Ok(set
                .rows
                .iter()
                .filter_map(|row| {
                    let id = Uuid::parse_str(&row.id).ok()?;
                    Some(CollectionFolderLocations {
                        id,
                        path: row.path.clone(),
                        physical_locations: set
                            .physical_locations
                            .get(&id)
                            .cloned()
                            .unwrap_or_default(),
                    })
                })
                .collect());
        }
        let rows = self.db.rows_of_type(type_name).await?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, path, data)| {
                Some(CollectionFolderLocations {
                    id: Uuid::parse_str(&id).ok()?,
                    path,
                    physical_locations: crate::item_data::stored_physical_locations(
                        data.as_deref(),
                    ),
                })
            })
            .collect())
    }

    /// The folders no delete may name: every library location and the data
    /// directory's collections and playlists folders, each as stored and
    /// expanded.
    async fn protected_paths(&self) -> Result<crate::item_deletion::ProtectedPaths, ServiceError> {
        let locations: Vec<String> = self
            .collection_folder_locations()
            .await?
            .into_iter()
            .flat_map(|folder| folder.physical_locations)
            .flat_map(|location| [self.virtual_paths.expand(&location), location])
            .collect();
        let folders = crate::item_deletion::PROTECTED_DATA_FOLDERS
            .iter()
            .flat_map(|folder| [self.virtual_paths.expand(folder), (*folder).to_owned()]);
        Ok(crate::item_deletion::ProtectedPaths::new(
            locations, folders,
        ))
    }

    /// Reads everything the page's parent-image blocks need, in as few round
    /// trips as the tree is deep: one narrow row read per hop of the walk
    /// (the page's episodes share one series, so a hop is a handful of ids),
    /// one by-name artist lookup when a `MusicAlbum` is on or above the page,
    /// and the collection folders only when some walk ran out of parents.
    ///
    /// The image rows themselves are NOT read here — the caller folds
    /// `image_ids` into the page's single `BaseItemImageInfos` read.
    async fn load_image_parents(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        owner: Option<Uuid>,
    ) -> Result<ImageParentGraph, ServiceError> {
        let mut graph = ImageParentGraph::default();
        // The loop of `AddInheritedImages` (:1655-1658) only starts on a
        // missing Logo or Thumb with a positive limit: `parent` is null on
        // entry, so `parent is Series` cannot start it, and Art is forced to
        // 0. A backdrop-only request therefore never walks — which is why the
        // walk is not read for it either. Whether the item's OWN tags already
        // cover Logo/Thumb is only known after `attach_images`, so this is
        // the superset; the walk itself decides.
        let walk_may_run =
            options.image_limit(ImageType::Logo) > 0 || options.image_limit(ImageType::Thumb) > 0;
        let primary_limit = options.image_limit(ImageType::Primary) > 0;

        let mut wanted: Vec<Uuid> = Vec::new();
        let mut walk_roots: Vec<Uuid> = Vec::new();
        let mut audio_roots: Vec<Uuid> = Vec::new();
        for item in items {
            let id = row_id(item);
            let row = ImageParent::from_entity(item, &self.virtual_paths);
            match row.kind {
                // The stored ids first; the parent too, for the
                // `FindParent<Season>()`/`FindParent<Series>()` fallbacks.
                BaseItemKind::Episode => {
                    wanted.extend(row.season_id);
                    wanted.extend(row.series_id);
                    wanted.extend(row.parent_id);
                }
                BaseItemKind::Season => {
                    wanted.extend(row.series_id);
                    wanted.extend(row.parent_id);
                }
                BaseItemKind::UserView if primary_limit => {
                    if let Some(display_parent) = playlists_view_display_parent(item) {
                        graph.playlists_view_parent.insert(id, display_parent);
                        wanted.push(display_parent);
                    }
                }
                kind if kinds::is_audio(kind) => {
                    wanted.extend(row.parent_id);
                    audio_roots.push(id);
                }
                _ => {}
            }
            if walk_may_run && kinds::supports_inherited_parent_images(row.kind) {
                wanted.extend(row.candidates().into_iter().flatten());
                wanted.extend(owner);
                walk_roots.push(id);
            }
            graph.rows.insert(id, row);
        }
        if wanted.is_empty() {
            return Ok(graph);
        }

        self.fetch_image_parent_rows(&mut graph, wanted, walk_may_run)
            .await?;
        // The album → artist hop exists only for the walk.
        let artist_ids_by_name = if walk_may_run {
            self.resolve_album_artists(&mut graph).await?
        } else {
            HashMap::new()
        };

        // The walks. A chain that runs out of parents consults the original
        // item's collection folder; those rows are read once, only when some
        // chain needs them, and the chains are then computed again.
        let mut needs_folders = false;
        let mut chains: HashMap<Uuid, Vec<Uuid>> = HashMap::with_capacity(walk_roots.len());
        for root in &walk_roots {
            let chain =
                graph.chain_for(*root, owner, &artist_ids_by_name, None, &mut needs_folders);
            chains.insert(*root, chain);
        }
        if needs_folders {
            let folders = self.collection_folder_locations().await?;
            for folder in &folders {
                graph
                    .rows
                    .entry(folder.id)
                    .or_insert_with(|| ImageParent::collection_folder(folder.path.clone()));
            }
            let mut unused = false;
            for root in &walk_roots {
                let chain = graph.chain_for(
                    *root,
                    owner,
                    &artist_ids_by_name,
                    Some(&folders),
                    &mut unused,
                );
                chains.insert(*root, chain);
            }
        }
        graph.chains = chains;
        for audio in audio_roots {
            if let Some(album) = graph.album_of(audio) {
                graph.album_of_audio.insert(audio, album);
            }
        }

        graph.image_ids = graph.image_ids_for(items);
        Ok(graph)
    }

    /// Resolves many `(by-name kind, CLEAN name)` pairs — the page's
    /// studios/genres/artists — to the by-name item ids their links open, in
    /// one query per family, bucketed by kind. Pairs with no id are absent.
    ///
    /// The caller passes values already normalized by
    /// [`crate::text_util::get_clean_value`] (the prefetch computes each name's
    /// clean form once and caches it for the projection); this must stay the
    /// same normalization the stored `CleanName`/`CleanValue` columns hold.
    ///
    /// Port of `_libraryManager.GetGenreId`/`GetMusicGenreId`/`GetStudioId`
    /// and `LinkedChildrenService.FindArtists`. Upstream hashes a name to the
    /// by-name item's id; here the item is found by type and clean name (see
    /// [`crate::item_repository::by_name_ids_by_clean_name`]), because a row
    /// an older Ferrofin scanned may carry its `ItemValues` id or a
    /// name-derived one. A name with no row derives its id
    /// (`Prefetched::by_name_id`, gl-1597).
    async fn resolve_by_name_ids(
        &self,
        clean_pairs: &[(BaseItemKind, String)],
    ) -> Result<HashMap<BaseItemKind, HashMap<String, Uuid>>, ServiceError> {
        // Artist names link to an actual `MusicArtist` item found by its clean
        // name (`LinkedChildrenService.FindArtists`), and a music video's album
        // to the `MusicAlbum` of that name (`SetMusicVideoProperties`) — both
        // independent of the `ItemValues` rows; a name with no such item has
        // no id at all.
        const ITEM_KINDS: [BaseItemKind; 2] = [BaseItemKind::MusicArtist, BaseItemKind::MusicAlbum];
        // Dedup the (kind, clean) keys we need.
        let want: std::collections::HashSet<&(BaseItemKind, String)> = clean_pairs.iter().collect();
        let (item_keys, keys): (Vec<_>, Vec<_>) = want
            .into_iter()
            .partition(|(kind, _)| ITEM_KINDS.contains(kind));
        let keys: Vec<(BaseItemKind, String)> = keys.into_iter().cloned().collect();
        // With the identity wired, a name with no row derives its id
        // (`Prefetched::by_name_id`), not the `ItemValues` id.
        let mut map = crate::item_repository::by_name_ids_by_clean_name(
            &self.db,
            &keys,
            self.by_name_identity.is_none(),
        )
        .await?;
        for kind in ITEM_KINDS {
            let cleans: Vec<&String> = item_keys
                .iter()
                .filter(|(k, _)| *k == kind)
                .map(|(_, clean)| clean)
                .collect();
            let type_name = crate::item_type_lookup::stored_type_name(kind).ok_or_else(|| {
                ServiceError::backend(format!("no stored type name for {kind:?}"))
            })?;
            let ids = crate::item_repository::item_ids_by_clean_name(&self.db, type_name, &cleans)
                .await?;
            map.insert(kind, ids);
        }
        Ok(map)
    }

    /// [`primary_image_aspect_ratio`] through this service's image processor.
    async fn primary_aspect_ratio(
        &self,
        item_id: Uuid,
        kind: BaseItemKind,
        images: &[ItemImageInfo],
    ) -> Option<f64> {
        primary_image_aspect_ratio(
            self.image_processor.as_ref(),
            self.metadata_root.as_ref(),
            item_id,
            kind,
            images,
        )
        .await
    }

    /// Computes the cache tag of one image of the item at `item_path` (its
    /// expanded `Path`, which the tag hashes: `GetImageCacheTag(item, image)
    /// => GetImageCacheTag(item.Path, image.DateModified)`), tolerating
    /// processor failures (logged-and-skipped in C#).
    async fn image_tag(&self, item_path: Option<&str>, image: &ItemImageInfo) -> Option<String> {
        self.image_processor
            .get_image_cache_tag(item_path, image)
            .await
            .ok()
            .flatten()
    }

    /// Records an image's blurhash under its tag on the DTO's blurhash map.
    fn record_blur_hash(dto: &mut BaseItemDto, image_type: ImageType, tag: &str, hash: &str) {
        dto.image_blur_hashes
            .get_or_insert_with(HashMap::new)
            .entry(image_type)
            .or_default()
            .insert(tag.to_owned(), hash.to_owned());
    }

    /// Computes an image's cache tag and, when present, records its blurhash —
    /// the port of C# `GetTagAndFillBlurhash`.
    async fn tag_and_fill_blur_hash(
        &self,
        dto: &mut BaseItemDto,
        item_path: Option<&str>,
        image: &ItemImageInfo,
    ) -> Option<String> {
        let tag = self.image_tag(item_path, image).await?;
        if let Some(hash) = image.blur_hash.as_deref().filter(|h| !h.is_empty()) {
            Self::record_blur_hash(dto, image.image_type, &tag, hash);
        }
        Some(tag)
    }

    /// Attaches the item's cast/crew people (port of `AttachPeople`), including
    /// each person's primary-image tag when available.
    async fn attach_people(
        &self,
        dto: &mut BaseItemDto,
        item: &BaseItemEntity,
        prefetched: &Prefetched,
    ) -> Result<(), ServiceError> {
        let item_id = row_id(item);
        // The page's credits and their images were bulk-loaded once by the
        // prefetch (a per-item get_people and per-person image read was the
        // N+1 cost of a large-cast item).
        let people = attach_order(
            prefetched
                .people
                .get(&item_id)
                .map_or(&[][..], Vec::as_slice),
        );
        let images_by_person = &prefetched.person_images;

        let mut list = Vec::with_capacity(people.len());
        for person in people {
            // The by-name `Person` item id (one per name, what favorites key
            // on). C# `AttachPeople` adds a `BaseItemPerson` only once the name
            // resolved to a `Person` item (`list.Add` sits inside the
            // `dictionary.TryGetValue` branch): a credit without one has no id a
            // client could follow, its `Peoples` row id being no item id.
            let Some(person_id) = prefetched
                .person_ids_by_name
                .get(person.name.as_str())
                .copied()
            else {
                continue;
            };
            // `GetTagAndFillBlurhash(dto, entity, ImageType.Primary)`: the
            // person's primary image tag, its blurhash recorded on the item.
            let primary_image_tag = match images_by_person
                .get(&person_id)
                .and_then(|images| images.iter().find(|i| i.image_type == ImageType::Primary))
            {
                Some(primary) => {
                    let person_path = prefetched.person_paths.get(&person_id).map(String::as_str);
                    self.tag_and_fill_blur_hash(dto, person_path, primary).await
                }
                None => None,
            };
            // Only the blurhash of the person's own image, under every image
            // type the item's map has (C# copies the map, keeping the entries
            // whose tag is the person's).
            let image_blur_hashes = dto.image_blur_hashes.as_ref().map(|hashes| {
                hashes
                    .iter()
                    .map(|(image_type, by_tag)| {
                        let own: HashMap<String, String> = by_tag
                            .iter()
                            .filter(|(tag, _)| {
                                primary_image_tag
                                    .as_deref()
                                    .is_some_and(|own| own.eq_ignore_ascii_case(tag))
                            })
                            .map(|(tag, hash)| (tag.clone(), hash.clone()))
                            .collect();
                        (*image_type, own)
                    })
                    .collect()
            });
            list.push(BaseItemPerson {
                name: Some(person.name.clone()),
                id: person_id,
                role: person.role.clone(),
                type_: person
                    .person_type
                    .as_deref()
                    .map_or(ferrofin_model::data::PersonKind::Unknown, |t| {
                        ferrofin_model::data::PersonKind::from_stored(t)
                    }),
                primary_image_tag,
                image_blur_hashes,
            });
        }
        dto.people = Some(list); // Jellyfin emits [] when People is requested but there are none
        Ok(())
    }

    /// `SeriesStudio` — `series.Studios.FirstOrDefault()`, field-gated.
    ///
    /// Port of the two identical `ItemFields.SeriesStudio` blocks upstream
    /// (v10.11.8 Emby.Server.Implementations/Dto/DtoService.cs:1228-1234 for an
    /// episode and :1256-1262 for a season). The value belongs to the SERIES,
    /// so it comes out of the page's prefetched series rows rather than off the
    /// item being projected — which is why Ferrofin, which only ever read the
    /// item's own columns here, emitted nothing at all.
    fn attach_series_studio(
        dto: &mut BaseItemDto,
        item: &BaseItemEntity,
        options: &DtoOptions,
        prefetched: &Prefetched,
    ) {
        if !options.contains_field(ItemFields::SeriesStudio) {
            return;
        }
        let Some(series_id) = item
            .series_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            return;
        };
        // `FirstOrDefault()` over the series' studio list, in stored order.
        dto.series_studio = prefetched
            .series_studios
            .get(&series_id)
            .and_then(|studios| split_multi(Some(studios.as_str())).into_iter().next());
    }

    /// Attaches the item's studios as name/id pairs (port of `AttachStudios`).
    fn attach_studios(dto: &mut BaseItemDto, item: &BaseItemEntity, prefetched: &Prefetched) {
        let studios = split_multi(item.studios.as_deref());
        let pairs = studios
            .into_iter()
            .map(|name| NameGuidPair {
                id: prefetched.by_name_id(BaseItemKind::Studio, &name),
                name: Some(name),
            })
            .collect();
        dto.studios = Some(pairs);
    }

    /// Attaches the item's genres as names and as name/id pairs (port of the
    /// `Genres`/`AttachGenreItems` block).
    fn attach_genres(dto: &mut BaseItemDto, item: &BaseItemEntity, prefetched: &Prefetched) {
        let genres = split_multi(item.genres.as_deref());
        let kind = genre_kind(item);
        let pairs = genres
            .iter()
            .map(|name| NameGuidPair {
                name: Some(name.clone()),
                id: prefetched.by_name_id(kind, name),
            })
            .collect();
        dto.genre_items = Some(pairs);
        dto.genres = Some(genres);
    }

    /// Attaches artist / album-artist names and name-id pairs (port of the
    /// `IHasArtist`/`IHasAlbumArtist` blocks). Artist item ids are the
    /// `MusicArtist` rows found by clean name.
    fn attach_artists(dto: &mut BaseItemDto, item: &BaseItemEntity, prefetched: &Prefetched) {
        // The distinct, non-blank names that match an actual `MusicArtist` item
        // (`GetArtists` → `FindArtists`), each paired with that item's id; a name
        // that matches none is omitted rather than given a made-up id.
        let pairs = |names: &[String]| -> Vec<NameGuidPair> {
            let mut seen = std::collections::HashSet::new();
            names
                .iter()
                .filter(|name| !name.trim().is_empty() && seen.insert(name.as_str()))
                .filter_map(|name| {
                    let clean = prefetched.clean_key(name);
                    prefetched
                        .lookup_clean(BaseItemKind::MusicArtist, &clean)
                        .map(|id| NameGuidPair {
                            name: Some(name.clone()),
                            id,
                        })
                })
                .collect()
        };

        // `IHasArtist`: `Artists` is the stored list (an empty array when there
        // are none), `ArtistItems` its linked subset.
        let artists = split_multi(item.artists.as_deref());
        dto.artist_items = Some(pairs(&artists));
        dto.artists = Some(artists);

        // `IHasAlbumArtist` (not a music video).
        if row_kind(item) != BaseItemKind::MusicVideo {
            let album_artists = split_multi(item.album_artists.as_deref());
            dto.album_artist = album_artists.first().cloned();
            dto.album_artists = Some(pairs(&album_artists));
        }
    }

    /// Applies the images (single-image tags + backdrops) to the DTO (port of
    /// the image loop in `AttachBasicFields`).
    /// `item_path` is the item's expanded `Path`, which its tags hash.
    async fn attach_images(
        &self,
        dto: &mut BaseItemDto,
        item_path: Option<&str>,
        images: &[ItemImageInfo],
        options: &DtoOptions,
    ) {
        dto.image_blur_hashes = Some(HashMap::new());

        // Backdrops (a "multiple" image type) up to the per-type limit.
        let backdrop_limit = options.image_limit(ImageType::Backdrop);
        if backdrop_limit > 0 {
            let backdrops: Vec<&ItemImageInfo> = images
                .iter()
                .filter(|i| i.image_type == ImageType::Backdrop)
                .take(usize::try_from(backdrop_limit).unwrap_or(usize::MAX))
                .collect();
            let mut tags = Vec::with_capacity(backdrops.len());
            for image in backdrops {
                if let Some(tag) = self.tag_and_fill_blur_hash(dto, item_path, image).await {
                    tags.push(tag);
                }
            }
            dto.backdrop_image_tags = Some(tags); // [] when the item has no backdrops (matches Jellyfin)
        }

        if options.enable_images {
            let mut image_tags = HashMap::new();
            for image in images
                .iter()
                .filter(|i| !image_type_allows_multiple(i.image_type))
                .filter(|i| options.image_limit(i.image_type) > 0)
            {
                if let Some(tag) = self.tag_and_fill_blur_hash(dto, item_path, image).await {
                    image_tags.insert(image.image_type, tag);
                }
            }
            // Always emit the map (empty `{}` when the item has no single-image
            // tags), matching Jellyfin's `dto.ImageTags = []` inside
            // `EnableImages`. A `None` here omits the field → the SDK sees null,
            // and the Android TV client NPEs on `getImageTags().containsKey(...)`
            // while binding a 16:9 card.
            dto.image_tags = Some(image_tags);
        }

        // Keep the blurhash map even when empty: Jellyfin sets
        // `dto.ImageBlurHashes = []` unconditionally in `AttachBasicFields` and
        // never nulls it, so strict clients that deref it (same crash class as
        // `ImageTags`) always see `{}`, not null.
    }

    /// `DtoService.AddInheritedImages` (v12 :1615-1721), ported line for line
    /// over the walk the prefetch resolved.
    ///
    /// The loop condition is upstream's exactly: it starts only on a missing
    /// Logo or Thumb with a positive limit (`parent` is null on entry, so
    /// `parent is Series` cannot start it), which is why a
    /// `EnableImageTypes=Primary,Backdrop` browse never carries
    /// `ParentBackdrop*` however many backdrops the series has; and it keeps
    /// going through a `Series` parent whatever the tags say. `artLimit` is
    /// forced to 0 ("For now. Emby apps are not using this").
    #[allow(clippy::too_many_lines)] // one C# method, kept in its shape
    async fn add_inherited_images(
        &self,
        dto: &mut BaseItemDto,
        item_id: Uuid,
        kind: BaseItemKind,
        options: &DtoOptions,
        prefetched: &Prefetched,
    ) {
        let graph = &prefetched.image_parents;
        // `if (item is UserView { ViewType: playlists } && GetImageLimit(Primary)
        //  > 0 && !DisplayParentId.IsEmpty())` (:1617-1630): the playlists view
        // shows its display parent's Primary image in place of its own.
        if kind == BaseItemKind::UserView
            && let Some(display_parent) = graph.playlists_view_parent.get(&item_id)
            && let Some(image) = prefetched
                .parent_images
                .get(display_parent)
                .and_then(|images| images.iter().find(|i| i.image_type == ImageType::Primary))
        {
            if let Some(tags) = dto.image_tags.as_mut() {
                tags.remove(&ImageType::Primary);
            }
            dto.parent_primary_image_item_id = Some(*display_parent);
            dto.parent_primary_image_tag = self
                .tag_and_fill_blur_hash(dto, graph.path_of(*display_parent), image)
                .await;
        }

        if !kinds::supports_inherited_parent_images(kind) {
            return;
        }

        let logo_limit = options.image_limit(ImageType::Logo);
        // `artLimit = 0;` — "For now. Emby apps are not using this" (:1643).
        let art_limit = 0;
        let thumb_limit = options.image_limit(ImageType::Thumb);
        let backdrop_limit = options.image_limit(ImageType::Backdrop);
        if logo_limit == 0 && art_limit == 0 && thumb_limit == 0 && backdrop_limit == 0 {
            return;
        }

        // `var imageTags = dto.ImageTags;` — the item's OWN tags, captured
        // once; parent tags never join it.
        let has_own = |dto: &BaseItemDto, image_type: ImageType| {
            dto.image_tags
                .as_ref()
                .is_some_and(|tags| tags.contains_key(&image_type))
        };
        let chain = graph.chains.get(&item_id).map_or(&[][..], Vec::as_slice);
        let mut hop = 0;
        let mut parent: Option<Uuid> = None;
        let parent_is_series = |graph: &ImageParentGraph, parent: Option<Uuid>| {
            parent.is_some_and(|p| {
                graph
                    .rows
                    .get(&p)
                    .is_some_and(|r| r.kind == BaseItemKind::Series)
            })
        };
        while (!has_own(dto, ImageType::Logo) && logo_limit > 0)
            || (!has_own(dto, ImageType::Art) && art_limit > 0)
            || (!has_own(dto, ImageType::Thumb) && thumb_limit > 0)
            || parent_is_series(graph, parent)
        {
            // `parent ??= isFirst ? GetImageDisplayParent(item, item) ?? owner
            //  : parent;` — the chain already holds each hop's answer.
            if parent.is_none() {
                parent = chain.get(hop).copied();
            }
            let Some(parent_id) = parent else {
                break;
            };
            let Some(parent_row) = graph.rows.get(&parent_id) else {
                break;
            };
            let all_images = prefetched
                .parent_images
                .get(&parent_id)
                .map_or(&[][..], Vec::as_slice);

            if logo_limit > 0
                && !has_own(dto, ImageType::Logo)
                && dto.parent_logo_item_id.is_none()
                && let Some(image) = all_images.iter().find(|i| i.image_type == ImageType::Logo)
            {
                dto.parent_logo_item_id = Some(parent_id);
                dto.parent_logo_image_tag = self
                    .tag_and_fill_blur_hash(dto, parent_row.path.as_deref(), image)
                    .await;
            }

            if art_limit > 0
                && !has_own(dto, ImageType::Art)
                && dto.parent_art_item_id.is_none()
                && let Some(image) = all_images.iter().find(|i| i.image_type == ImageType::Art)
            {
                dto.parent_art_item_id = Some(parent_id);
                dto.parent_art_image_tag = self
                    .tag_and_fill_blur_hash(dto, parent_row.path.as_deref(), image)
                    .await;
            }

            // `(dto.ParentThumbItemId is null || parent is Series) && parent is
            //  not ICollectionFolder && parent is not UserView` (:1690).
            if thumb_limit > 0
                && !has_own(dto, ImageType::Thumb)
                && (dto.parent_thumb_item_id.is_none() || parent_row.kind == BaseItemKind::Series)
                && !matches!(
                    parent_row.kind,
                    BaseItemKind::CollectionFolder
                        | BaseItemKind::BasePluginFolder
                        | BaseItemKind::PlaylistsFolder
                        | BaseItemKind::ManualPlaylistsFolder
                        | BaseItemKind::UserView
                )
                && let Some(image) = all_images.iter().find(|i| i.image_type == ImageType::Thumb)
            {
                dto.parent_thumb_item_id = Some(parent_id);
                dto.parent_thumb_image_tag = self
                    .tag_and_fill_blur_hash(dto, parent_row.path.as_deref(), image)
                    .await;
            }

            // Backdrops only when neither the item nor an earlier parent had
            // any (:1701-1710), up to `backdropLimit` of them.
            let own_backdrops = dto
                .backdrop_image_tags
                .as_ref()
                .is_some_and(|tags| !tags.is_empty());
            let parent_backdrops = dto
                .parent_backdrop_image_tags
                .as_ref()
                .is_some_and(|tags| !tags.is_empty());
            if backdrop_limit > 0 && !(own_backdrops || parent_backdrops) {
                let backdrops: Vec<&ItemImageInfo> = all_images
                    .iter()
                    .filter(|i| i.image_type == ImageType::Backdrop)
                    .take(usize::try_from(backdrop_limit).unwrap_or(usize::MAX))
                    .collect();
                if !backdrops.is_empty() {
                    let mut tags = Vec::with_capacity(backdrops.len());
                    for image in backdrops {
                        if let Some(tag) = self
                            .tag_and_fill_blur_hash(dto, parent_row.path.as_deref(), image)
                            .await
                        {
                            tags.push(tag);
                        }
                    }
                    dto.parent_backdrop_item_id = Some(parent_id);
                    dto.parent_backdrop_image_tags = Some(tags);
                }
            }

            if !kinds::supports_inherited_parent_images(parent_row.kind) {
                break;
            }
            // `parent = GetImageDisplayParent(parent, item);` — the next hop,
            // or null, which the loop head turns into a break.
            hop += 1;
            parent = chain.get(hop).copied();
            if parent.is_none() {
                break;
            }
        }
    }

    /// `GetTagAndFillBlurhash(dto, parent, ImageType.Primary)` for a parent
    /// row the prefetch read: its first Primary image's cache tag, with the
    /// blurhash recorded on the way.
    async fn parent_primary_tag(
        &self,
        dto: &mut BaseItemDto,
        parent_id: Uuid,
        prefetched: &Prefetched,
    ) -> Option<String> {
        let image = prefetched
            .parent_images
            .get(&parent_id)?
            .iter()
            .find(|i| i.image_type == ImageType::Primary)?;
        let parent_path = prefetched.image_parents.path_of(parent_id);
        self.tag_and_fill_blur_hash(dto, parent_path, image).await
    }

    /// Builds the full DTO for one item row (port of `GetBaseItemDtoInternal` +
    /// `AttachBasicFields`), honoring every [`DtoOptions`] toggle.
    ///
    /// `prefetched` carries the relation rows bulk-loaded for the page (a
    /// single item is a page of one) — `build_dto` itself issues no per-item
    /// relation queries, so the N+1 projection path no longer exists.
    #[allow(clippy::too_many_lines)]
    async fn build_dto(
        &self,
        item: &BaseItemEntity,
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
        prefetched: &mut Prefetched,
        repeated: bool,
    ) -> Result<BaseItemDto, ServiceError> {
        let item_id = row_id(item);
        let kind = row_kind(item);

        let images = if options.enable_images
            || options.contains_field(ItemFields::PrimaryImageAspectRatio)
        {
            take_or_clone(&mut prefetched.images, &item_id, repeated).unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut dto = BaseItemDto {
            id: item_id,
            server_id: Some(self.server_id.clone()),
            // Clients see `GetClientTypeName` (`LiveTvChannel` → "TvChannel",
            // `LiveTvProgram` → "Program"); the internal `kind` keeps driving
            // the per-kind gates below.
            type_: client_kind(kind),
            media_type: parse_media_type(item.media_type.as_deref()),
            ..BaseItemDto::default()
        };

        // People.
        if options.contains_field(ItemFields::People) {
            self.attach_people(&mut dto, item, prefetched).await?;
        }

        // Primary-image aspect ratio.
        if options.contains_field(ItemFields::PrimaryImageAspectRatio) {
            dto.primary_image_aspect_ratio =
                self.primary_aspect_ratio(item_id, kind, &images).await;
        }

        // Display-preferences id. `BaseItem.DisplayPreferencesId`
        // (v10.11.8 MediaBrowser.Controller/Entities/BaseItem.cs:243-251) keys
        // display prefs by the item's TYPE, not by the item —
        // `thisType == typeof(Folder) ? Id : thisType.FullName.GetMD5()` — with
        // `CollectionFolder` overriding it back to `Id`
        // (CollectionFolder.cs:55). Two episodes of the same series therefore
        // share one key, which is what makes "sort this view by X" stick across
        // a library instead of being re-chosen per item.
        if options.contains_field(ItemFields::DisplayPreferencesId) {
            dto.display_preferences_id = Some(display_preferences_id(kind, item_id));
        }

        // User-specific play-state.
        if user.is_some() {
            // C# `BaseItem.GetPlayAccess`: the saved playback permission alone,
            // with no administrator exception or additional parental check.
            if options.contains_field(ItemFields::PlayAccess) {
                dto.play_access = Some(
                    if prefetched
                        .content_permissions
                        .as_ref()
                        .is_some_and(|policy| policy.enable_media_playback)
                    {
                        ferrofin_model::library::PlayAccess::Full
                    } else {
                        ferrofin_model::library::PlayAccess::None
                    },
                );
            }
            if options.enable_user_data {
                dto.user_data = take_or_clone(&mut prefetched.user_data, &item_id, repeated);
                // C# `BaseItem.FillUserDataDtoValues`: a positive resume position
                // over a known runtime becomes `PlayedPercentage` — the value
                // client progress bars render on posters and resume rows. Chosen
                // by class: `Folder` overrides it without calling the base
                // (Folder.cs:2024), so a by-name artist never gets one.
                if !kinds::is_folder(kind)
                    && let Some(ud) = dto.user_data.as_mut()
                {
                    fill_leaf_played_percentage(ud, item.run_time_ticks);
                    // `resumeData?.ApplyTo(dto.UserData)` (DtoService.cs:680):
                    // a video's completion follows its version played last.
                    if let Some(resume) = prefetched.version_resume.get(&item_id) {
                        resume.apply_to(ud);
                    }
                }
                // Folder UserData carries UnplayedItemCount = unplayed leaf
                // descendants; leaf items leave it unset. The branch keys on the
                // runtime C# `IsFolder` (`runtime_is_folder`): pure by-name
                // kinds never enter it, a MusicArtist only when physically
                // parented.
                //
                // Port of `Folder.FillUserDataDtoValues` (v12.0-rc7
                // MediaBrowser.Controller/Entities/Folder.cs:1938-1990). Its
                // ENTRY guard is `SupportsUserDataFromChildren` — false for
                // every `ICollectionFolder` (which includes `BasePluginFolder`,
                // so the playlists folder too), `UserView`, `UserRootFolder`
                // and `Channel`. Past that guard the two numbers have DIFFERENT
                // gates and must stay so: `RecursiveItemCount` is gated on its
                // FIELD alone, the played numbers on `SupportsPlayedStatus`.
                // Measured on the oracle: a MusicAlbum carries
                // RecursiveItemCount=3 and NO PlayedPercentage, because
                // MusicAlbum overrides SupportsPlayedStatus to false while
                // SupportsUserDataFromChildren stays true. Ferrofin emitted
                // neither, on any folder.
                if runtime_is_folder(item)
                    && kinds::supports_user_data_from_children(kind)
                    && let Some(c) = prefetched.played_counts.get(&item_id).copied()
                {
                    // `Folder.FillUserDataDtoValues` (Folder.cs:1938) runs two
                    // INDEPENDENT gates behind `SupportsUserDataFromChildren`:
                    // `RecursiveItemCount` on the FIELD alone (:1974) —
                    // `GetRecursiveChildCount(user)` (recursive, non-folder,
                    // non-virtual, total record count, i.e. the unplayed query
                    // minus `IsPlayed = false`, which is exactly `total`) — and
                    // the unplayed count on `SupportsPlayedStatus` (:1979). They
                    // are not the same set: `MusicArtist.SupportsPlayedStatus`
                    // is false (MusicArtist.cs:47), which is why Jellyfin's
                    // artist body carries `RecursiveItemCount` and no
                    // `UnplayedItemCount`. Both read the same recursive
                    // non-folder/non-virtual count the prefetch already ran, so
                    // this costs no extra query.
                    if options.contains_field(ItemFields::RecursiveItemCount) {
                        dto.recursive_item_count = Some(c.total);
                    }
                    // Upstream fills the dto `GetUserDataDto` built, keyed by
                    // the item's first user-data key. The page's batch holds
                    // it for every item; none is made up here, so a folder
                    // the manager answered nothing for is never keyed by its
                    // guid.
                    if kinds::supports_played_status(
                        kind,
                        parse_media_type(item.media_type.as_deref()),
                    ) && let Some(user_data) = dto.user_data.as_mut()
                    {
                        fill_folder_played(user_data, c);
                    }
                }
            }
        }

        // `if (!dto.ChildCount.HasValue && item.SourceType == SourceType.Library)
        //  { if (item is MusicAlbum || item is Season || item is Playlist)
        //      { dto.ChildCount = dto.RecursiveItemCount; … } }`
        // (Emby.Server.Implementations/Dto/DtoService.cs:473-480). NOT gated on
        // the `ChildCount` field — the comment upstream is "for these types we
        // can try to optimize and assume these values will be equal" — which is
        // why a live 10.11.8 answers `ChildCount: 3` for an album on a page that
        // never asked for it. `attach_child_count` already has `??=` semantics,
        // so the real count still wins where one was asked for.
        //
        // The `SourceType == Library` guard costs nothing to honour here: the
        // three kinds named are library kinds, and the guide's `LiveTV`-sourced
        // rows are not among them.
        //
        // The shortcut has a SECOND half, which Ferrofin used to drop:
        //     var folderChildCount = folder.LinkedChildren.Length;
        //     // The default is an empty array, so we can't reliably use the
        //     // count when it's empty
        //     if (folderChildCount > 0) { dto.ChildCount ??= folderChildCount; }
        // (DtoService.cs:481-486). It is what gives a Playlist a `ChildCount` on
        // a page that asked for neither `ChildCount` nor `RecursiveItemCount` —
        // a playlist's entries ARE its linked children, so the count is real
        // there, while a MusicAlbum's/Season's linked-children array is empty
        // and the `> 0` test keeps it out. The whole shortcut lives inside
        // `AttachUserSpecificInfo`, which upstream calls only for a user; the
        // first half is already user-gated in effect (`recursive_item_count` is
        // only ever set under `user.is_some()`), so only this half needs to say
        // so out loud.
        if dto.child_count.is_none()
            && matches!(
                kind,
                BaseItemKind::MusicAlbum | BaseItemKind::Season | BaseItemKind::Playlist
            )
        {
            // `if (dto.RecursiveItemCount > 0) dto.ChildCount = dto.RecursiveItemCount;`
            // (v12 DtoService.cs:614-617) — a zero count does not become a
            // `ChildCount: 0`; the linked-children half and the real count
            // still get their turn.
            dto.child_count = dto.recursive_item_count.filter(|count| *count > 0);
            if dto.child_count.is_none() && user.is_some() {
                dto.child_count = prefetched
                    .linked_child_counts
                    .get(&item_id)
                    .copied()
                    .filter(|count| *count > 0);
            }
        }

        // `if (options.ContainsField(ItemFields.CumulativeRunTimeTicks))
        //  { dto.CumulativeRunTimeTicks = item.RunTimeTicks; }`
        // (v12 DtoService.cs:633-636). It sits in the `item.IsFolder` branch of
        // `AttachUserSpecificInfo`, which `GetBaseItemDtoInternal` calls only
        // `if (user is not null)` (:389-392) — so an anonymous caller never
        // gets it, whatever the fields say. Not under `EnableUserData`, though.
        // The value is the folder's own stored runtime — measured: J's
        // MusicAlbum returns CumulativeRunTimeTicks=60000000 next to the
        // RunTimeTicks=60000000.
        // Both gates key on the runtime `IsFolder` (`runtime_is_folder`):
        // a by-name Genre row is a plain `BaseItem` upstream, and never enters
        // the branch, whatever its stored flag.
        let runtime_folder = user.is_some() && runtime_is_folder(item);
        if runtime_folder && options.contains_field(ItemFields::CumulativeRunTimeTicks) {
            dto.cumulative_run_time_ticks = item.run_time_ticks;
        }

        // `if (options.ContainsField(ItemFields.DateLastMediaAdded))
        //  { dto.DateLastMediaAdded = folder.DateLastMediaAdded; }` (v12
        // DtoService.cs:638-641), in the same user-gated folder branch. The
        // entity → domain mapper substitutes `DateTime.MinValue` for a NULL
        // column (`BaseItemMapper.cs:200`: `entity.DateLastMediaAdded ??
        // DateTime.SpecifyKind(DateTime.MinValue, DateTimeKind.Utc)`), so a
        // folder that never had media added still carries
        // `0001-01-01T00:00:00.0000000Z` — a user view, say — where copying the
        // nullable column omitted the key.
        if runtime_folder && options.contains_field(ItemFields::DateLastMediaAdded) {
            dto.date_last_media_added = Some(
                item.date_last_media_added
                    .unwrap_or_else(ferrofin_model::json::datetime::dotnet_min),
            );
        }

        // Media sources. Jellyfin only attaches these for `IHasMediaSources`
        // (video/audio) — a Genre/Studio/Person/folder has no playable source, so
        // it must not carry a spurious one (C# `DtoService` gates on the interface).
        // A Live TV channel IS `IHasMediaSources`, but its `GetMediaSources`
        // override returns the one Placeholder source, not a probed file.
        if options.contains_field(ItemFields::MediaSources) && is_live_tv_channel(kind) {
            let mut source = ferrofin_model::dto::MediaSourceInfo {
                id: Some(item_id.simple().to_string()),
                name: item.name.clone(),
                path: item.path.clone(),
                run_time_ticks: item.run_time_ticks,
                type_: ferrofin_model::dto::MediaSourceType::Placeholder,
                is_infinite_stream: item.run_time_ticks.is_none(),
                ..ferrofin_model::dto::MediaSourceInfo::default()
            };
            // `GetStaticMediaSources`' per-user tail runs for a channel too
            // (`MediaSourceManager.cs:405-418`), never with a remembered
            // selection (`LiveTvChannel.EnableRememberingTrackSelections` is
            // false), and with the row's media type: Audio for a radio
            // channel, as `PlaybackInfo` reads it.
            if let Some(user) = user {
                let media_type = item.media_type.as_deref();
                crate::media_source_manager::StreamDefaults::apply(
                    media_type,
                    &mut source,
                    user,
                    (None, None),
                    item.original_language.as_deref(),
                );
                if let Some(permissions) = prefetched.playback_permissions {
                    permissions.apply(media_type, &mut source);
                }
            }
            dto.media_sources = Some(vec![source]);
        } else if options.contains_field(ItemFields::MediaSources)
            && (kinds::is_video(kind) || kinds::is_audio(kind))
        {
            // The rows and their streams are already prefetched, so assemble
            // the static sources directly — no per-item retrieve_item +
            // streams_dto. Every version of the item is a source, its own
            // first (`GetStaticMediaSources` → `Video.GetMediaSources`).
            //
            // The item's own streams and attachments move into its source
            // unless something on the page reads them again: its next
            // occurrence, or another page item whose group lists it
            // (`alt_referenced`). A version's rows are copied, since every
            // page item whose group reaches that version reads them. Nothing
            // later reads the item's own entry: with its sources on the DTO,
            // the `MediaStreams` field reads its own source instead.
            let own_pinned = repeated || prefetched.alt_referenced.contains(&item_id);
            let streams = &mut prefetched.media_streams;
            let attachments = &mut prefetched.media_attachments;
            let mut sources = prefetched.versions.media_sources(item, |row| {
                let id = row_id(row);
                let pinned = own_pinned || id != item_id;
                crate::media_source_manager::FerrofinMediaSourceManager::static_source(
                    row,
                    take_or_clone(streams, &id, pinned).unwrap_or_default(),
                    take_or_clone(attachments, &id, pinned).unwrap_or_default(),
                )
            });
            // `GetStaticMediaSources(item, true, user)`: the DTO always asks for
            // path substitution, on the path `BaseItemMapper.Map` expanded
            // (rows from readers outside the item repository hold it as stored).
            for source in &mut sources {
                self.virtual_paths.expand_in_place(&mut source.path);
                crate::media_source_manager::map_source_path(
                    source,
                    &prefetched.path_substitutions,
                );
                normalize_media_source_container(source);
            }
            // A version the user may not open is no source for them; the item
            // itself always is (`MediaSourceManager.cs:397-403`).
            if let Some(visible) = &prefetched.version_visible {
                sources.retain(|s| {
                    s.id.as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        .is_none_or(|id| id == item_id || visible.contains(&id))
                });
            }
            // The rest of `GetStaticMediaSources`' per-user tail
            // (`MediaSourceManager.cs:405-418`), as `PlaybackInfo` runs it:
            // each source gets the user's default audio and subtitle streams
            // and subtitle scores, then the policy's `Supports*` flags.
            if let Some(user) = user {
                let remembered = prefetched
                    .remembered_streams
                    .get(&item_id)
                    .copied()
                    .unwrap_or_default();
                // `GetInheritedOriginalLanguage()`: an episode without its
                // own falls back to its series' (`Episode.cs:157-160`; a
                // season has no sources, so it never gets here).
                let original_language = item.original_language.as_deref().or_else(|| {
                    (kind == BaseItemKind::Episode)
                        .then_some(item.series_id.as_deref())
                        .flatten()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        .and_then(|id| prefetched.series_original_languages.get(&id))
                        .map(String::as_str)
                });
                let media_type = item.media_type.as_deref();
                for source in &mut sources {
                    crate::media_source_manager::StreamDefaults::apply(
                        media_type,
                        source,
                        user,
                        remembered,
                        original_language,
                    );
                    if let Some(permissions) = prefetched.playback_permissions {
                        permissions.apply(media_type, source);
                    }
                }
            }
            let resume = &prefetched.version_user_data;
            crate::video_versions::put_resumed_version_first(item, &mut sources, |id| {
                resume.get(&id)
            });
            dto.media_sources = Some(sources);
        }

        // Studios.
        if options.contains_field(ItemFields::Studios) {
            Self::attach_studios(&mut dto, item, prefetched);
        }

        self.attach_basic_fields(
            &mut dto, item, kind, &images, options, owner_id, prefetched, repeated,
        )
        .await?;

        let perms = prefetched.content_permissions.as_ref();
        if options.contains_field(ItemFields::CanDelete) {
            // C# `user is null ? item.CanDelete() : item.CanDelete(user)` — the
            // one implementation the delete endpoints answer `401` by, so the
            // menu jellyfin-web shows from this field and the endpoint agree.
            dto.can_delete = Some(crate::item_deletion::can_delete(
                item,
                kind,
                &prefetched.delete_facts,
            ));
        }
        if options.contains_field(ItemFields::CanDownload) {
            dto.can_download = Some(
                can_download_file(item, kind)
                    && (user.is_none() || perms.is_some_and(|p| p.enable_content_downloading)),
            );
        }

        // `DtoService.cs:443-456`: a video a live capture is still writing is
        // a recording in progress, whatever its library made of it.
        if let Some(path) = item
            .path
            .as_deref()
            .filter(|path| prefetched.active_recordings.contains(*path))
        {
            as_recording_in_progress(&mut dto);
            if let Some(live_tv) = self.live_tv.get() {
                live_tv
                    .add_info_to_recording_dto(&self.virtual_paths.expand(path), &mut dto)
                    .await?;
            }
        }

        Ok(dto)
    }

    /// Sets the simple scalar/collection fields and the kind-specific extras on
    /// the DTO (port of `AttachBasicFields`).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn attach_basic_fields(
        &self,
        dto: &mut BaseItemDto,
        item: &BaseItemEntity,
        kind: BaseItemKind,
        images: &[ItemImageInfo],
        options: &DtoOptions,
        _owner_id: Option<Uuid>,
        prefetched: &mut Prefetched,
        repeated: bool,
    ) -> Result<(), ServiceError> {
        let item_id = row_id(item);
        // The item's `Path` as `BaseItemMapper.Map` reads it (`ExpandVirtualPath`:
        // an adopted genre's `%MetadataPath%/Genre/Action` is a real path). The
        // item repository's rows are expanded already; this also covers the rows
        // other readers hand the projection. `Path` maps it, and the item's image
        // tags hash it.
        let item_path = item
            .path
            .as_deref()
            .map(|stored| self.virtual_paths.expand_cow(stored));

        // `if (item is IHasCollectionType hasCollectionType) dto.CollectionType =
        // hasCollectionType.CollectionType;` (DtoService.cs:1061-1064) — set for
        // EVERY endpoint and gated by no `ItemFields` flag, which is why it must
        // live here and not be backfilled per handler. jellyfin-web keys a
        // library's whole presentation off it.
        dto.collection_type = collection_type_of(item, kind);

        if options.contains_field(ItemFields::DateCreated) {
            dto.date_created = item.date_created;
        }

        // `DateLastMediaAdded` and `CumulativeRunTimeTicks` are set by the
        // user-gated folder branch in `build_dto` (C# `AttachUserSpecificInfo`),
        // not here: `AttachBasicFields` never touches either.

        if options.contains_field(ItemFields::Etag) {
            dto.etag = Some(compute_etag(item.date_last_saved));
        }

        if options.contains_field(ItemFields::Settings) {
            dto.lock_data = Some(item.is_locked);
            dto.forced_sort_name = item.forced_sort_name.clone();
            dto.preferred_metadata_country_code = item.preferred_metadata_country_code.clone();
            dto.preferred_metadata_language = item.preferred_metadata_language.clone();
            // `dto.LockedFields = item.LockedFields` (`DtoService.cs:1120`):
            // the stored set, `[]` when the item has none.
            dto.locked_fields = Some(
                prefetched
                    .locked_fields
                    .get(&item_id)
                    .cloned()
                    .unwrap_or_default(),
            );
        }

        dto.end_date = item.end_date;

        // `dto.Container = item.Container` (`DtoService.cs:1125`): the container
        // the probe stored (`FFProbeVideoInfo`/`AudioFileProber` are its only
        // writers), so folders, by-name items, photos and books have none. A
        // video or audio file not probed yet answers its extension where
        // upstream answers null, so it keeps a label: one scanned before audio
        // probes stored their container, or on a server without ffprobe.
        dto.container = crate::item_data::stored_container(item.data.as_deref()).or_else(|| {
            // A disc rip's path is its folder (`/m/Movie.2010`), which has
            // no extension to give.
            let media = matches!(item.media_type.as_deref(), Some("Video" | "Audio"));
            (media && !item.is_folder && !crate::item_data::path_is_directory(item))
                .then_some(item.path.as_deref())
                .flatten()
                .and_then(|p| std::path::Path::new(p).extension())
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
        });

        // Gated scalar defaults Jellyfin emits when the field is requested (item_detail, not lists).
        if options.contains_field(ItemFields::EnableMediaSourceDisplay) {
            dto.enable_media_source_display = Some(true);
        }
        if options.contains_field(ItemFields::SpecialFeatureCount) {
            dto.special_feature_count = Some(
                prefetched
                    .extra_counts
                    .get(&item_id)
                    .copied()
                    .unwrap_or_default()
                    .special_features,
            );
        }
        if options.contains_field(ItemFields::LocalTrailerCount) {
            dto.local_trailer_count = Some(
                prefetched
                    .extra_counts
                    .get(&item_id)
                    .copied()
                    .unwrap_or_default()
                    .local_trailers,
            );
        }

        // Jellyfin emits an empty [] / {} for these when the field is requested but the item has
        // none (its DtoService always assigns the collection), so populate the empty default.
        if options.contains_field(ItemFields::ExternalUrls) {
            // Built here rather than behind a manager seam, so a page
            // of items costs the one batched id read the prefetch already did
            // instead of a query per item (C# builds them inside `DtoService`
            // from the item's already-loaded `ProviderIds` for the same reason).
            let empty = HashMap::new();
            let series_ids = item
                .series_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                .and_then(|id| prefetched.series_provider_ids.get(&id));
            // C# reads `season.Series.DisplayOrder` / `episode.Series.DisplayOrder`
            // — the OWNING SERIES' value, out of its `Data` blob. Reading the
            // season's or episode's own blob would always find nothing, and
            // gating on `kind == Series` would never fire, because only a
            // Season/Episode link consults it at all.
            let display_order = item
                .series_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                .and_then(|id| prefetched.series_display_order.get(&id));
            let linked = ferrofin_providers::ExternalIdItem {
                kind,
                provider_ids: prefetched.provider_ids.get(&item_id).unwrap_or(&empty),
                index_number: item.index_number.and_then(|n| i32::try_from(n).ok()),
                parent_index_number: item.parent_index_number.and_then(|n| i32::try_from(n).ok()),
                series_provider_ids: series_ids,
                series_display_order: display_order.map(String::as_str),
                musicbrainz_server: &self.musicbrainz_server,
            };
            let mut external_urls = ferrofin_providers::external_urls(&linked);
            for rules in &prefetched.page_rules {
                ferrofin_providers::add_plugin_links(
                    &mut external_urls,
                    &linked,
                    &rules.item_links,
                );
            }
            dto.external_urls = Some(external_urls);
        }

        if options.contains_field(ItemFields::Tags) {
            dto.tags = Some(split_multi(item.tags.as_deref()));
        }

        // Images (single-type tags + backdrops), then the parents' images the
        // item borrows (C# `AddInheritedImages`, called from
        // `AttachBasicFields` right after `ParentId`).
        self.attach_images(dto, item_path.as_deref(), images, options)
            .await;
        self.add_inherited_images(dto, item_id, kind, options, prefetched)
            .await;

        // Width/Height are the item's OWN stored dimensions — the video/photo
        // frame size on `BaseItem.Width`/`Height` (BaseItem.cs:405/407) — read
        // straight off the row by `DtoService` (DtoService.cs:1478-1494) and
        // emitted only when positive. NOT the primary image's dimensions: a
        // folder stores 0 and upstream therefore omits both, where sourcing them
        // from the generated poster made every library folder claim the poster's
        // size.
        if options.contains_field(ItemFields::Width)
            && let Some(width) = item.width.filter(|w| *w > 0)
        {
            dto.width = i32::try_from(width).ok();
        }
        if options.contains_field(ItemFields::Height)
            && let Some(height) = item.height.filter(|h| *h > 0)
        {
            dto.height = i32::try_from(height).ok();
        }

        if options.contains_field(ItemFields::Genres) {
            Self::attach_genres(dto, item, prefetched);
        }

        dto.index_number = item.index_number.and_then(|n| i32::try_from(n).ok());
        dto.parent_index_number = item.parent_index_number.and_then(|n| i32::try_from(n).ok());

        // `if (item.IsFolder) dto.IsFolder = true; else if (item is IHasMediaSources)
        // dto.IsFolder = false;` (DtoService.cs:1180-1187): a by-name artist is not
        // a folder, so its DTO carries no `IsFolder`.
        if runtime_is_folder(item) {
            dto.is_folder = Some(true);
        } else if kinds::is_video(kind) || kinds::is_audio(kind) || is_live_tv_channel(kind) {
            // A Live TV channel is `IHasMediaSources`, so C# sets IsFolder=false;
            // a programme is neither a folder nor a source, so its stays unset.
            dto.is_folder = Some(false);
        }

        // C# skips LocationType for `LiveTvProgram`, and `LiveTvChannel`
        // overrides it to `Remote`; everything else derives from the row.
        if is_live_tv_program(kind) {
            // absent on programme DTOs
        } else if is_live_tv_channel(kind) {
            dto.location_type = Some(LocationType::Remote);
        } else {
            // Port of `BaseItem.LocationType` (v10.11.8 BaseItem.cs:319-336,
            // master :327-344 — identical): it is derived from the **Path**,
            // not from `IsVirtualItem`. An empty path is `Virtual`; a path
            // carrying a scheme other than `file://` is `Remote`
            // (`ManagedFileSystem.IsPathFile`, :526-535); anything else is
            // `FileSystem`. Keying it on `IsVirtualItem` reported `FileSystem`
            // for every pathless row — including the default-constructed
            // by-name item `GenresController.GetGenre` answers a slug miss
            // with, where Jellyfin says `Virtual`.
            //
            // The `SourceType == SourceType.Channel → Remote` arm is not
            // reachable here: `SourceType` is not a `BaseItems` column, and a
            // channel-sourced item is served by the Live TV arms above.
            dto.location_type = Some(location_type_of(item.path.as_deref()));
        }

        dto.audio = item.audio.and_then(program_audio_from_disc);
        dto.critic_rating = item.critic_rating.map(f64_to_f32);

        if options.contains_field(ItemFields::RemoteTrailers) {
            // Trailers live in the serialized `Data` blob (Jellyfin's only home
            // for them); the scan writes them there from TMDB/NFO.
            dto.remote_trailers = Some(
                crate::item_data::read_remote_trailers(item.data.as_deref())
                    .into_iter()
                    .map(|(name, url)| ferrofin_model::entities_media::MediaUrl {
                        url: Some(url),
                        name,
                    })
                    .collect(),
            );
        }

        dto.name = item.name.clone();
        dto.official_rating = item.official_rating.clone();
        // `Container` has no dedicated column on the row at this layer (it lives in
        // the serialized `Data` blob, not yet parsed here), so it stays `None`.

        if options.contains_field(ItemFields::Overview) {
            dto.overview = item.overview.clone();
        }
        if options.contains_field(ItemFields::OriginalTitle) {
            dto.original_title = item.original_title.clone();
        }
        // `dto.OriginalLanguage = item.OriginalLanguage` (`DtoService.cs:1235`):
        // no field gate, every kind, the item's own value (no series
        // inheritance). The row reaches C# through `BaseItemMapper.cs:105`,
        // whose assignment runs the `BaseItem.OriginalLanguage` setter, so a
        // stored `"English"` is served as `"en"`.
        dto.original_language = item
            .original_language
            .as_deref()
            .map(crate::localization_manager::normalize_original_language);
        if options.contains_field(ItemFields::ParentId) {
            // `dto.ParentId = item.DisplayParentId` (`DtoService.cs:1237-1240`):
            // an episode's season (a virtual season's episode is stored under
            // the series), a season's series, else the stored parent. The
            // `Guid` is non-nullable, so an item with none sends `Guid.Empty`,
            // which the serializer writes as `null`: the key is kept.
            let display_parent = match BaseItemKind::from_stored_type_name(&item.type_) {
                Some(BaseItemKind::Episode) => item.season_id.as_deref(),
                Some(BaseItemKind::Season) => item.series_id.as_deref(),
                _ => item.parent_id.as_deref(),
            };
            dto.parent_id = Some(stored_id(display_parent).unwrap_or_default());
        }
        if options.contains_field(ItemFields::Path) {
            // `DtoService.GetMappedPath` (`DtoService.cs:1827`): a file-protocol
            // path after the network substitutions, of the expanded path.
            dto.path = item_path.as_deref().map(|path| {
                if crate::media_info_resolver::is_file_protocol(path) {
                    path_after_network_substitution(path, &prefetched.path_substitutions)
                } else {
                    path.to_owned()
                }
            });
        }

        dto.premiere_date = item.premiere_date;
        dto.production_year = item.production_year.and_then(|y| i32::try_from(y).ok());

        if options.contains_field(ItemFields::ProviderIds) {
            // {} when none (matches Jellyfin).
            dto.provider_ids = Some(
                take_or_clone(&mut prefetched.provider_ids, &item_id, repeated).unwrap_or_default(),
            );
        }

        dto.run_time_ticks = item.run_time_ticks;

        if options.contains_field(ItemFields::SortName) {
            // C# `BaseItem.SortName` always derives from the name when no sort name
            // is stored/forced. Ferrofin stores it for scanned items but not for
            // by-name items (Genre/Studio/Person), so derive it here when empty.
            dto.sort_name = item
                .sort_name
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.name
                        .as_deref()
                        .map(ferrofin_util::sort_name::create_sort_name)
                });
        }
        if options.contains_field(ItemFields::CustomRating) {
            dto.custom_rating = item.custom_rating.clone();
        }
        if options.contains_field(ItemFields::Taglines) {
            dto.taglines = Some(match item.tagline.as_deref() {
                Some(t) if !t.is_empty() => vec![t.to_owned()],
                _ => Vec::new(),
            });
        }

        if let Some(rating) = item.community_rating.map(f64_to_f32).filter(|r| *r > 0.0) {
            dto.community_rating = Some(rating);
        }

        // Audio-normalization gain: LUFS wins over a stored gain (−18 LUFS ref).
        if let Some(lufs) = item.lufs.map(f64_to_f32) {
            dto.normalization_gain = Some(-18.0 - lufs);
        } else if let Some(gain) = item.normalization_gain.map(f64_to_f32) {
            dto.normalization_gain = Some(gain);
        }

        // Audio extras.
        if kinds::is_audio(kind) {
            dto.album = item.album.clone();
            dto.extra_type = item.extra_type.and_then(extra_type_from_disc);
            // `var albumParent = audio.AlbumEntity;` — `FindParent<MusicAlbum>()`,
            // the first MusicAlbum up the parent chain (v12 DtoService.cs:
            // 1207-1222): `AlbumId`, the album's Primary tag (+ blurhash), and
            // the album's normalization gain (LUFS first, −18 LUFS reference).
            // `AudioBook : Audio` upstream, so it enters too — and finds no
            // album above its books library, as upstream.
            if let Some(album_id) = prefetched
                .image_parents
                .album_of_audio
                .get(&item_id)
                .copied()
            {
                dto.album_id = Some(album_id);
                dto.album_primary_image_tag =
                    self.parent_primary_tag(dto, album_id, prefetched).await;
                if let Some(album) = prefetched.image_parents.rows.get(&album_id) {
                    if let Some(lufs) = album.lufs.map(f64_to_f32) {
                        dto.album_normalization_gain = Some(-18.0 - lufs);
                    } else if let Some(gain) = album.normalization_gain.map(f64_to_f32) {
                        dto.album_normalization_gain = Some(gain);
                    }
                }
            }
        }

        // Artists / album-artists — only the kinds that implement C#
        // `IHasArtist`/`IHasAlbumArtist` (Audio, AudioBook, MusicAlbum,
        // MusicVideo) carry them; Jellyfin never emits artist fields elsewhere.
        if kinds::has_artist_fields(kind) {
            Self::attach_artists(dto, item, prefetched);
        }

        // `dto.HasLyrics = audio.GetMediaStreams().Any(s => s.Type ==
        // MediaStreamType.Lyric)` (v10.11.8 Emby.Server.Implementations/Dto/
        // DtoService.cs:308-311). NOT field-gated, and NOT true-only: Jellyfin
        // sends `false` on every `Audio` DTO with no lyric stream, and omitting
        // the key is the null-where-Jellyfin-sends-non-null shape strict clients
        // crash on. `AudioBook : Audio` upstream, so the predicate is
        // `kinds::is_audio`.
        if kinds::is_audio(kind) {
            dto.has_lyrics = Some(prefetched.has_lyrics.contains(&item_id));
        }

        // Video extras.
        if kinds::is_video(kind) {
            // `dto.VideoType = video.VideoType; dto.Video3DFormat = …;
            // dto.IsoType = …` (DtoService.cs:1409-1411), read off `Data`.
            let format = crate::item_data::video_format(item.data.as_deref());
            dto.video_type = Some(format.video_type);
            dto.video3d_format = format.video3d_format;
            dto.iso_type = format.iso_type;
            // `IHasAspectRatio.AspectRatio` (v12.2 DtoService.cs:1138) and,
            // only when true, `ISupportsPlaceHolders.IsPlaceHolder` (:1290):
            // `Video` implements both, off its `Data`.
            let display = crate::item_data::video_display(item.data.as_deref());
            dto.aspect_ratio = display.aspect_ratio;
            if display.is_place_holder {
                dto.is_place_holder = Some(true);
            }
            // `SetMusicVideoProperties` (:842-860): the album, and the id of the
            // `MusicAlbum` of that name when one exists.
            if kind == BaseItemKind::MusicVideo {
                if let Some(album) = item.album.as_deref().filter(|a| !a.is_empty()) {
                    dto.album_id = prefetched
                        .lookup_clean(BaseItemKind::MusicAlbum, &prefetched.clean_key(album));
                }
                dto.album = item.album.clone();
            }
            dto.extra_type = item.extra_type.and_then(extra_type_from_disc);
            // C# only assigns when true, so the key is absent otherwise (the
            // `skip_serializing_if` on the DTO matches that omission).
            if prefetched.has_subtitles.contains(&item_id) {
                dto.has_subtitles = Some(true);
            }
            // `if (video.AdditionalParts.Length != 0) dto.PartCount =
            // video.AdditionalParts.Length + 1;` (DtoService.cs:1418-1421) —
            // a stacked video counts itself and its other parts, read off its
            // own `Data`; no `ItemFields` gate, no query.
            let parts = crate::video_versions::additional_part_count(item.data.as_deref());
            if parts != 0 {
                dto.part_count = i32::try_from(parts + 1).ok();
            }

            // `MediaSourceCount` (v12 DtoService.cs:1319-1343): emitted only
            // when the count `!= 1`. `Video.GetMediaSourceCount` is `linked +
            // local + 1`, and an alternate version answers with its PRIMARY's
            // count (Video.cs:255-280) — so a page item that IS an alternate
            // reads the count prefetched under its primary's id.
            //
            // The per-user arm (`GetAllVersions().Count(v => v.Id ==
            // video.Id || v.IsVisibleStandalone(user))`, :1430-1444) counts
            // only the versions the user may see, over the group the
            // prefetch read (`version_visible`, the user's parental-rating
            // and tag rules).
            if options.contains_field(ItemFields::MediaSourceCount) {
                let primary_id = item
                    .primary_version_id
                    .as_deref()
                    .and_then(|p| Uuid::parse_str(p).ok())
                    .unwrap_or(item_id);
                let alternates = prefetched
                    .alternate_counts
                    .get(&primary_id)
                    .copied()
                    .unwrap_or(0);
                let count = match &prefetched.version_visible {
                    Some(visible) if alternates > 0 => prefetched
                        .versions
                        .all_version_ids(item)
                        .into_iter()
                        .filter(|id| *id == item_id || visible.contains(id))
                        .count(),
                    _ => alternates + 1,
                };
                if count != 1 {
                    dto.media_source_count = i32::try_from(count).ok();
                }
            }

            if options.contains_field(ItemFields::Trickplay) {
                // `TrickplayManager.GetTrickplayManifest`: every local source
                // with rows, in source order. Jellyfin emits {} when requested
                // but there is no manifest.
                // The prefetch lists every page video; the fallback (its own
                // source) is never taken.
                let sources = prefetched
                    .trickplay_sources
                    .get(&item_id)
                    .map_or_else(|| std::slice::from_ref(&item_id), Vec::as_slice);
                dto.trickplay = Some(to_trickplay_manifest(sources, &prefetched.trickplay));
            }
        }

        // Chapters — [] when requested but there are none (matches Jellyfin).
        // v12 moved the assignment OUT of the `item is Video` block
        // (DtoService.cs:1358-1361: `if (options.ContainsField(Chapters))
        // dto.Chapters = _chapterManager.GetChapters(item.Id).ToList();`), so
        // every kind carries the key — a folder, a series, a user view, a
        // Live TV channel — as `[]`. Only media rows are asked for rows (the
        // prefetch reads `media_ids`); everything else answers empty.
        if options.contains_field(ItemFields::Chapters) {
            let mut chapters =
                take_or_clone(&mut prefetched.chapters, &item_id, repeated).unwrap_or_default();
            // Each extracted chapter thumbnail needs its cache tag: clients gate
            // the chapter image request on `ImageTag`, so without it the
            // thumbnails never load however well the extraction ran. Port of
            // `ChapterRepository.Map(chapter, e.Item.Path)`: `GetImageCacheTag(
            // baseItemPath, chapter.ImageDateModified)` for a chapter with an
            // image, where the item path is the one STORED, which upstream
            // always writes through `ReverseVirtualPath`: this server's data
            // or metadata directory as its token (`reverse`), whichever form
            // Ferrofin stored. Only a video under one of those directories (a
            // recording in the default `{data}/livetv/recordings`) hashes
            // otherwise than its own images, which hash the expanded path.
            let stored_path = item_path
                .as_deref()
                .map(|path| self.virtual_paths.reverse(path));
            for chapter in &mut chapters {
                if chapter.image_path.as_deref().is_none_or(str::is_empty) {
                    continue;
                }
                chapter.image_tag = self
                    .image_processor
                    .get_image_cache_tag_for_path(
                        stored_path.as_deref().unwrap_or_default(),
                        chapter.image_date_modified,
                    )
                    .await
                    .ok()
                    .flatten();
            }
            dto.chapters = Some(chapters);
        }

        // Media streams. When the map is read here (no source on the DTO to
        // read instead, below), this is the LAST read of this id's stream rows,
        // so no reader remains and the entry can be moved out rather than cloned —
        // unless one does: a repeated id is projected again, and an id some
        // other page item lists as a merged alternate is read while projecting
        // THAT item, both after this point. (When the `MediaSources` block ran —
        // its field requested, the kind video or audio — the item's own source
        // is on the DTO and is read instead, so the map is not read here: that
        // block may already have moved the entry into the source. When it did
        // not run, there was no earlier read at all.)
        //
        // C# assigns for every `IHasMediaSources` item, empty list or not, and
        // for no other kind (`DtoService.cs:1467-1494`): a programme, a book
        // or a photo never gets the field, even with stream rows.
        if options.contains_field(ItemFields::MediaStreams)
            && kinds::implements_has_media_sources(kind)
        {
            if is_live_tv_channel(kind) {
                // A channel's `GetMediaStreams()` override is always `[]` — the
                // field is present-and-empty on the channel detail, never
                // probed rows.
                dto.media_streams = Some(Vec::new());
            } else {
                // With the item's sources on the DTO, C# reads the streams
                // off the item's own source (`DtoService.cs:1473-1485`) — the
                // very objects the per-user tail scored — so a detail page
                // asking for both fields sees the same subtitle `Score`s in
                // both. That source was built from these same rows, so they
                // are read only when there is no source to read instead.
                let own_id = item_id.simple().to_string();
                let streams = match dto.media_sources.as_deref() {
                    Some(sources) if !sources.is_empty() => sources
                        .iter()
                        .filter(|s| {
                            s.id.as_deref()
                                .is_some_and(|id| id.eq_ignore_ascii_case(&own_id))
                        })
                        .flat_map(|s| s.media_streams.iter().cloned())
                        .collect(),
                    _ => {
                        let pinned = repeated || prefetched.alt_referenced.contains(&item_id);
                        take_or_clone(&mut prefetched.media_streams, &item_id, pinned)
                            .unwrap_or_default()
                    }
                };
                // An unprobed or unreadable file has no rows: `[]`, not absent.
                dto.media_streams = Some(streams);
            }
        }

        // Episode extras.
        if kind == BaseItemKind::Episode {
            let data = crate::item_data::parse_data(item.data.as_deref());
            let number = |key| {
                data.get(key)
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
            };
            dto.index_number_end = number("IndexNumberEnd");
            if options.contains_field(ItemFields::SpecialEpisodeNumbers) {
                dto.airs_after_season_number = number("AirsAfterSeasonNumber");
                dto.airs_before_episode_number = number("AirsBeforeEpisodeNumber");
                dto.airs_before_season_number = number("AirsBeforeSeasonNumber");
            }
            dto.series_name = item.series_name.clone();
            dto.season_name = item.season_name.clone();
            // `dto.SeasonId = episode.SeasonId; dto.SeriesId = episode.SeriesId`
            // (`DtoService.cs:1531-1532`): non-nullable, so an empty one is `null`.
            dto.season_id = Some(stored_id(item.season_id.as_deref()).unwrap_or_default());
            dto.series_id = Some(stored_id(item.series_id.as_deref()).unwrap_or_default());

            // v12 DtoService.cs:1430-1464. "this block will add the series
            // poster for episodes without a poster" — ungated by fields or
            // `EnableImages`: `SeriesPrimaryImageTag` always, and the series'
            // aspect ratio when the episode shows no Primary of its own
            // (`dto.ImageTags is null || !ContainsKey(Primary)` — with images
            // switched off `ImageTags` IS null, so the series ratio lands even
            // on an episode that has a poster).
            let graph = &prefetched.image_parents;
            let episode_series = graph.series_of(item_id);
            if let Some(series_id) = episode_series {
                dto.series_primary_image_tag =
                    self.parent_primary_tag(dto, series_id, prefetched).await;
                if !dto
                    .image_tags
                    .as_ref()
                    .is_some_and(|tags| tags.contains_key(&ImageType::Primary))
                {
                    dto.primary_image_aspect_ratio = self
                        .primary_aspect_ratio(
                            series_id,
                            BaseItemKind::Series,
                            prefetched
                                .parent_images
                                .get(&series_id)
                                .map_or(&[][..], Vec::as_slice),
                        )
                        .await;
                }
            }
            // `if (options.GetImageLimit(ImageType.Primary) > 0)`: the
            // season's Primary as the parent poster, else the series' (:1447-1464).
            if options.image_limit(ImageType::Primary) > 0 {
                let season_tag = match graph.season_of(item_id) {
                    Some(season_id) => self
                        .parent_primary_tag(dto, season_id, prefetched)
                        .await
                        .map(|tag| (season_id, tag)),
                    None => None,
                };
                if let Some((season_id, tag)) = season_tag {
                    dto.parent_primary_image_item_id = Some(season_id);
                    dto.parent_primary_image_tag = Some(tag);
                } else if let (Some(series_id), Some(tag)) =
                    (episode_series, dto.series_primary_image_tag.clone())
                {
                    dto.parent_primary_image_item_id = Some(series_id);
                    dto.parent_primary_image_tag = Some(tag);
                }
            }
            Self::attach_series_studio(dto, item, options, prefetched);
        }

        // Season extras.
        if kind == BaseItemKind::Season {
            dto.series_name = item.series_name.clone();
            // `dto.SeriesId = season.SeriesId` (`DtoService.cs:1594`).
            dto.series_id = Some(stored_id(item.series_id.as_deref()).unwrap_or_default());
            Self::attach_series_studio(dto, item, options, prefetched);
            // v12 DtoService.cs:1503-1516 — the series poster for seasons
            // without a poster, same shape as the episode block, and no
            // `ParentPrimaryImage*` for a season.
            if let Some(series_id) = prefetched.image_parents.series_of(item_id) {
                dto.series_primary_image_tag =
                    self.parent_primary_tag(dto, series_id, prefetched).await;
                if !dto
                    .image_tags
                    .as_ref()
                    .is_some_and(|tags| tags.contains_key(&ImageType::Primary))
                {
                    dto.primary_image_aspect_ratio = self
                        .primary_aspect_ratio(
                            series_id,
                            BaseItemKind::Series,
                            prefetched
                                .parent_images
                                .get(&series_id)
                                .map_or(&[][..], Vec::as_slice),
                        )
                        .await;
                }
            }
        }

        // Book extras — port of `DtoService.SetBookProperties`, which projects
        // the one `IHasSeries` field a book carries (the book series its
        // filename or containing folder names). Upstream has no equivalent for
        // `AudioBook`, so neither do we.
        if kind == BaseItemKind::Book {
            dto.series_name = item.series_name.clone();
        }

        // `dto.AirDays = series.AirDays; dto.AirTime = series.AirTime;
        //  dto.Status = series.Status?.ToString();` (v12 DtoService.cs:1481-1483).
        // None of the three has a column: they live in the `Data` blob
        // (`"AirDays":["Monday"]`, `"AirTime":"20:00"`, `"Status":"Ended"`),
        // written by the NFO/TVDB/TMDB appliers and by Jellyfin itself on an
        // adopted database. `AirDays` is a non-nullable array upstream
        // (`Series.cs` initialises it empty), so a blob without the key still
        // serializes `[]` — never null, the shape strict clients crash on.
        if kind == BaseItemKind::Series {
            let fields = crate::item_data::read_series_fields(item.data.as_deref());
            dto.air_days = Some(fields.air_days.unwrap_or_default());
            dto.air_time = fields.air_time;
            dto.status = fields.status;
        }

        // `if (item is IHasDisplayOrder hasDisplayOrder) dto.DisplayOrder =
        // hasDisplayOrder.DisplayOrder;` (`DtoService.cs:1207-1210`): a
        // series' episode ordering and a collection's child ordering, both
        // kept in the `Data` blob. The web editor's "Display order" select
        // reads it.
        if kind == BaseItemKind::Series {
            let order = ferrofin_providers::tvdb::display_order_of(item.data.as_deref());
            dto.display_order = Some(order).filter(|order| !order.is_empty());
        } else if kind == BaseItemKind::BoxSet {
            // `BoxSet`'s constructor sets `DisplayOrder = "PremiereDate"`, which
            // stands until the set stores one of its own (a stored blank one
            // is written back as it is).
            let data = crate::item_data::parse_data(item.data.as_deref());
            dto.display_order = Some(
                data.get("DisplayOrder")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("PremiereDate")
                    .to_owned(),
            );
        }

        // Production locations.
        if options.contains_field(ItemFields::ProductionLocations) {
            let locations = split_multi(item.production_locations.as_deref());
            if !locations.is_empty() || kind == BaseItemKind::Movie {
                dto.production_locations = Some(locations);
            }
        }

        if options.contains_field(ItemFields::Width)
            && let Some(width) = item
                .width
                .and_then(|w| i32::try_from(w).ok())
                .filter(|w| *w > 0)
        {
            dto.width = Some(width);
        }
        if options.contains_field(ItemFields::Height)
            && let Some(height) = item
                .height
                .and_then(|h| i32::try_from(h).ok())
                .filter(|h| *h > 0)
        {
            dto.height = Some(height);
        }

        // `if (options.ContainsField(ItemFields.IsHD)) { if (item.IsHD)
        //  dto.IsHD = true; }` (v12 DtoService.cs:1555-1562) — true-only, so
        // the key is absent on an SD file. `BaseItem.IsHD => Height >= 720`
        // (BaseItem.cs:404) for EVERY kind; a folder stores no height and is
        // never HD.
        if options.contains_field(ItemFields::IsHd) && item.height.is_some_and(|h| h >= 720) {
            dto.is_hd = Some(true);
        }

        dto.channel_id = item
            .channel_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok());

        attach_photo_exif(dto, item);
        attach_photo_album(dto, item, &prefetched.photo_album_names);

        Ok(())
    }

    /// All provider ids for `item_ids` in one query per chunk, keyed by item
    /// id, each item's `(ProviderId, ProviderValue)` pairs in row order (the
    /// form the user-data keys read; [`provider_id_maps`] makes the DTO's).
    /// Prefetched for the page so the per-item lookup does not fan out
    /// across the 2-connection pool.
    async fn load_provider_ids_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
        let mut map: HashMap<Uuid, Vec<(String, String)>> = HashMap::with_capacity(item_ids.len());
        if item_ids.is_empty() {
            return Ok(map);
        }
        for chunk in ferrofin_db::padded_in_chunks(item_ids, self.db.backend().list_max()) {
            let ph = ferrofin_db::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT "ItemId", "ProviderId", "ProviderValue" FROM "BaseItemProviders"
                   WHERE "ItemId" IN ({ph})"#,
            );
            let mut query = sql::query_as::<(String, String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for (item_id, key, value) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let Ok(id) = Uuid::parse_str(&item_id) {
                    map.entry(id).or_default().push((key, value));
                }
            }
        }
        Ok(map)
    }

    /// The `DisplayOrder` of each of `series_ids` that declares one.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn load_series_display_order(
        &self,
        series_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, ServiceError> {
        let mut map: HashMap<Uuid, String> = HashMap::new();
        if series_ids.is_empty() {
            return Ok(map);
        }
        let stored: Vec<String> = series_ids.iter().copied().map(guid_to_db).collect();
        for (item_id, data) in self.db.item_data_blobs(&stored).await? {
            if let Ok(id) = Uuid::parse_str(&item_id)
                && let Some(order) = crate::item_data::read_data_string(
                    &crate::item_data::parse_data(Some(&data)),
                    "DisplayOrder",
                )
            {
                map.insert(id, order);
            }
        }
        Ok(map)
    }

    /// The `Studios` column of the given series rows, for the `SeriesStudio` a
    /// season's/episode's DTO carries (C# `series.Studios.FirstOrDefault()`).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn load_series_studios(
        &self,
        series_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, ServiceError> {
        let mut map: HashMap<Uuid, String> = HashMap::new();
        if series_ids.is_empty() {
            return Ok(map);
        }
        let stored: Vec<String> = series_ids.iter().copied().map(guid_to_db).collect();
        for (item_id, studios) in self.db.item_studios(&stored).await? {
            if let Ok(id) = Uuid::parse_str(&item_id) {
                map.insert(id, studios);
            }
        }
        Ok(map)
    }

    /// The `OriginalLanguage` of the given series rows, which their episodes
    /// inherit when they have none (`Episode.GetInheritedOriginalLanguage`).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn load_series_original_languages(
        &self,
        series_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, ServiceError> {
        if series_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let stored: Vec<String> = series_ids.iter().copied().map(guid_to_db).collect();
        Ok(self
            .db
            .item_original_languages(&stored)
            .await?
            .into_iter()
            .filter_map(|(id, language)| Uuid::parse_str(&id).ok().map(|id| (id, language)))
            .collect())
    }

    /// Names the given PhotoAlbum rows, for the `Album`/`AlbumId` a photo's DTO
    /// carries (C# `DtoService.SetPhotoProperties` reads `Photo.AlbumEntity`).
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn load_photo_album_names(
        &self,
        album_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, ServiceError> {
        let mut map: HashMap<Uuid, String> = HashMap::with_capacity(album_ids.len());
        if album_ids.is_empty() {
            return Ok(map);
        }
        // Only a real PhotoAlbum names a photo: a loose photo hangs off the
        // library's collection folder, and calling that an album would send the
        // client somewhere that is not one. The filter lives in the query.
        let stored: Vec<String> = album_ids.iter().copied().map(guid_to_db).collect();
        for (item_id, name) in self.db.photo_album_names(&stored).await? {
            if let Ok(id) = Uuid::parse_str(&item_id) {
                map.insert(id, name);
            }
        }
        Ok(map)
    }

    /// Resolves by-name item counts for the whole page: groups the by-name rows
    /// by kind and issues one batched count query per kind (instead of one per
    /// row — the `ItemCounts` N+1 on an Artists/Genres/Persons page).
    async fn name_counts_batch(
        &self,
        items: &[BaseItemEntity],
        user: Option<&UserEntity>,
    ) -> Result<HashMap<Uuid, ItemCounts>, ServiceError> {
        // The rows carry their own `Name`/`CleanName`, so the count service
        // keys off those instead of re-selecting them for the page.
        let mut by_kind: HashMap<BaseItemKind, Vec<NameItemRow<'_>>> = HashMap::new();
        for item in items {
            let kind = row_kind(item);
            if related_item_kinds(kind).is_some() {
                by_kind.entry(kind).or_default().push(NameItemRow {
                    id: row_id(item),
                    name: item.name.as_deref(),
                    clean_name: item.clean_name.as_deref(),
                });
            }
        }
        let access_filter = access_filter_for(user);
        let mut out = HashMap::new();
        for (kind, rows) in by_kind {
            let related = related_item_kinds(kind).unwrap_or(&[]);
            out.extend(
                self.item_counts
                    .get_item_counts_for_name_items(kind, &rows, related, &access_filter)
                    .await?,
            );
        }
        Ok(out)
    }
}

/// Copies a by-name item's related counts onto its DTO (the count-assignment
/// tail of C# `SetItemByNameInfo`); `ChildCount` is the per-kind total.
fn apply_name_counts(dto: &mut BaseItemDto, counts: &ItemCounts) {
    dto.album_count = Some(counts.album_count);
    dto.artist_count = Some(counts.artist_count);
    dto.episode_count = Some(counts.episode_count);
    dto.movie_count = Some(counts.movie_count);
    dto.music_video_count = Some(counts.music_video_count);
    dto.program_count = Some(counts.program_count);
    dto.series_count = Some(counts.series_count);
    dto.song_count = Some(counts.song_count);
    dto.trailer_count = Some(counts.trailer_count);
    dto.child_count = Some(total_item_count(counts));
}

/// The related item kinds counted for a by-name item (port of the C#
/// `_relatedItemKinds` frozen dictionary).
fn related_item_kinds(kind: BaseItemKind) -> Option<&'static [BaseItemKind]> {
    match kind {
        BaseItemKind::MusicArtist => Some(&[
            BaseItemKind::Audio,
            BaseItemKind::MusicAlbum,
            BaseItemKind::MusicVideo,
        ]),
        BaseItemKind::MusicGenre => Some(&[
            BaseItemKind::Audio,
            BaseItemKind::MusicAlbum,
            BaseItemKind::MusicArtist,
            BaseItemKind::MusicVideo,
        ]),
        BaseItemKind::Person => Some(&[
            BaseItemKind::Audio,
            BaseItemKind::AudioBook,
            BaseItemKind::Book,
            BaseItemKind::Episode,
            BaseItemKind::Movie,
            BaseItemKind::LiveTvProgram,
            BaseItemKind::MusicAlbum,
            BaseItemKind::MusicArtist,
            BaseItemKind::MusicVideo,
            BaseItemKind::Series,
            BaseItemKind::Trailer,
        ]),
        BaseItemKind::Genre | BaseItemKind::Studio | BaseItemKind::Year => Some(&[
            BaseItemKind::Audio,
            BaseItemKind::Episode,
            BaseItemKind::Movie,
            BaseItemKind::LiveTvProgram,
            BaseItemKind::MusicAlbum,
            BaseItemKind::MusicArtist,
            BaseItemKind::MusicVideo,
            BaseItemKind::Series,
            BaseItemKind::Trailer,
        ]),
        _ => None,
    }
}

/// The access filter for the item-by-name count queries: scoped to the user when
/// one is present.
fn access_filter_for(user: Option<&UserEntity>) -> ferrofin_traits::options::InternalItemsQuery {
    ferrofin_traits::options::InternalItemsQuery {
        user: user.cloned().map(Arc::new),
        ..Default::default()
    }
}

/// The id that keys display preferences for an item of this kind.
///
/// Port of `BaseItem.DisplayPreferencesId` (`MediaBrowser.Controller/Entities/
/// BaseItem.cs:244-251`):
///
/// ```csharp
/// var thisType = GetType();
/// return thisType == typeof(Folder) ? Id : thisType.FullName.GetMD5();
/// ```
///
/// So it is a function of the item's **type**, not of the item: every `Movie`
/// on the server reports `dbf7709c41faaa746463d67978eb863d`, and every `Year`
/// reports `ff93de5e82fcf2878bb0087b4854a1a5`. Ferrofin used to answer with the
/// item id, which gave each item a private display-preferences row — the
/// opposite of the sharing the field exists for, and a per-item divergence on
/// every DTO.
///
/// Two kinds keep the item id: a plain `Folder` (the `typeof(Folder)` arm
/// above) and `CollectionFolder`, which overrides the property with
/// `=> Id` (`CollectionFolder.cs:55`) so each library folder keeps its own
/// view settings. A kind with no stored type name has no `FullName` to hash and
/// keeps its id.
fn display_preferences_id(kind: BaseItemKind, item_id: Uuid) -> String {
    if matches!(kind, BaseItemKind::Folder | BaseItemKind::CollectionFolder) {
        return item_id.simple().to_string();
    }
    crate::item_type_lookup::stored_type_name(kind).map_or_else(
        || item_id.simple().to_string(),
        |name| {
            ferrofin_common::extensions::get_md5(name)
                .simple()
                .to_string()
        },
    )
}

/// Sums the per-kind counts into the total child count (port of
/// `ItemCounts.TotalItemCount`).
///
/// All **eleven** counts, including `BoxSetCount` and `BookCount`:
/// `MediaBrowser.Model/Dto/ItemCounts.cs:84-87` sums them too, even though the
/// nine assigned onto the DTO in `SetItemByNameInfo` do not include them.
fn total_item_count(counts: &ferrofin_model::dto::ItemCounts) -> i32 {
    counts.album_count
        + counts.artist_count
        + counts.book_count
        + counts.box_set_count
        + counts.episode_count
        + counts.movie_count
        + counts.music_video_count
        + counts.program_count
        + counts.series_count
        + counts.song_count
        + counts.trailer_count
}

/// Maps a stored `ProgramAudio` discriminant onto the enum.
fn program_audio_from_disc(disc: i32) -> Option<ferrofin_model::dto::ProgramAudio> {
    use ferrofin_model::dto::ProgramAudio;
    Some(match disc {
        0 => ProgramAudio::Mono,
        1 => ProgramAudio::Stereo,
        2 => ProgramAudio::Dolby,
        3 => ProgramAudio::DolbyDigital,
        4 => ProgramAudio::Thx,
        5 => ProgramAudio::Atmos,
        _ => return None,
    })
}

/// Narrows an [`f64`] rating/gain to the [`f32`] the DTO carries.
#[allow(clippy::cast_possible_truncation)]
fn f64_to_f32(value: f64) -> f32 {
    value as f32
}

/// `AttachPeople`'s order (`DtoService.cs:900-935`) over an item's credits
/// as `GetPeople` returns them (`ListOrder`): by `SortOrder ?? int.MaxValue`,
/// then by kind — actors, guest stars, directors, writers, then producers
/// and composers together, then everyone else — a stable sort, so ties keep
/// the credit order. Credits with an order (a TMDB cast's billing, an NFO's
/// `<sortorder>`) lead; the crew, which has none, groups by kind after them.
fn attach_order(
    people: &[ferrofin_db::entities::base_items::PeopleEntity],
) -> Vec<&ferrofin_db::entities::base_items::PeopleEntity> {
    use ferrofin_model::data::PersonKind;
    let kind_rank = |person: &ferrofin_db::entities::base_items::PeopleEntity| match person
        .person_type
        .as_deref()
        .map(ferrofin_model::data::PersonKind::from_stored)
    {
        Some(PersonKind::Actor) => 0,
        Some(PersonKind::GuestStar) => 1,
        Some(PersonKind::Director) => 2,
        Some(PersonKind::Writer) => 3,
        Some(PersonKind::Producer | PersonKind::Composer) => 4,
        _ => 10,
    };
    let mut ordered: Vec<&ferrofin_db::entities::base_items::PeopleEntity> =
        people.iter().collect();
    ordered.sort_by_key(|person| {
        (
            person.sort_order.unwrap_or_else(|| i64::from(i32::MAX)),
            kind_rank(person),
        )
    });
    ordered
}

/// The DTO's `mediaSourceId → (width → TrickplayInfoDto)` manifest
/// (`TrickplayManager.GetTrickplayManifest`, `TrickplayManager.cs:741-758`):
/// each of `sources` that has stored rows, in that order, keyed by its
/// dashless id (`MediaSourceInfo.Id`).
fn to_trickplay_manifest(
    sources: &[Uuid],
    rows: &HashMap<Uuid, HashMap<i32, ferrofin_db::entities::playback::TrickplayInfoEntity>>,
) -> ferrofin_model::dto::TrickplayManifest {
    sources
        .iter()
        .filter_map(|source| {
            let by_width = rows.get(source).filter(|rows| !rows.is_empty())?;
            let widths = by_width
                .iter()
                .map(|(width, info)| (*width, to_trickplay_dto(info)))
                .collect();
            Some((source.simple().to_string(), widths))
        })
        .collect()
}

/// Maps one stored trickplay row onto its wire DTO.
fn to_trickplay_dto(
    info: &ferrofin_db::entities::playback::TrickplayInfoEntity,
) -> TrickplayInfoDto {
    TrickplayInfoDto {
        width: info.width,
        height: info.height,
        tile_width: info.tile_width,
        tile_height: info.tile_height,
        thumbnail_count: info.thumbnail_count,
        interval: info.interval,
        bandwidth: info.bandwidth,
    }
}

/// `DtoService.GetPrimaryImageAspectRatio` (v12 :1745-1775) over a set of
/// already-loaded image rows: `None` when there is no primary image; the kind's
/// `GetDefaultPrimaryImageAspectRatio()` for a remote image or one whose
/// dimensions cannot be read (`Series` 2/3, `BaseItem` 0 — emitted as `0`, as
/// upstream does); else width / height. Shared with the search hints, which
/// upstream fill through the same `IDtoService` call.
///
/// A Live TV item's row with no stored size is probed only from `metadata_root`
/// ([`live_tv_image_is_internal`]). Any other file counts as unreadable, so a
/// row reveals nothing of the file it names. Upstream opens it.
pub(crate) async fn primary_image_aspect_ratio(
    processor: &dyn ImageProcessor,
    metadata_root: Option<&DirectoryPath>,
    item_id: Uuid,
    kind: BaseItemKind,
    images: &[ItemImageInfo],
) -> Option<f64> {
    let primary = images.iter().find(|i| i.image_type == ImageType::Primary)?;
    if !primary.is_local_file() {
        return Some(kinds::default_primary_image_aspect_ratio(kind));
    }
    let probes_the_file = primary.width <= 0 || primary.height <= 0;
    if probes_the_file && (is_live_tv_channel(kind) || is_live_tv_program(kind)) {
        let internal = match metadata_root {
            Some(root) => live_tv_image_is_internal(&primary.path, &root.resolve()).await,
            None => false,
        };
        if !internal {
            return Some(kinds::default_primary_image_aspect_ratio(kind));
        }
    }
    match processor.get_item_image_dimensions(item_id, primary).await {
        Ok(dim) if dim.width > 0 && dim.height > 0 => {
            Some(f64::from(dim.width) / f64::from(dim.height))
        }
        _ => Some(kinds::default_primary_image_aspect_ratio(kind)),
    }
}

#[async_trait]
impl ferrofin_traits::dto::DtoService for FerrofinDtoService {
    async fn get_base_item_dto(
        &self,
        item: &BaseItemEntity,
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError> {
        // A single item is a batch of one: the same prefetched projection path
        // as a page. Only a folder's played/total counts differ: by id they
        // are counted per item, as upstream's `GetBaseItemDto` counts them.
        //
        // `retrieved_by_id: true` — this is the projection of a row the caller
        // fetched by id, and C# `BaseItemRepository.RetrieveItem` unconditionally
        // `.Include(e => e.Provider)`s (v12.4 `BaseItemRepository.Querying.cs:569`)
        // where a list query only does so for `ItemFields.ProviderIds`
        // (`ApplyNavigations`, `BaseItemRepository.QueryBuilding.cs:257-260`). That
        // difference is observable: it decides whether a movie's `UserData.Key`
        // is its IMDb id or its guid.
        self.project(
            std::slice::from_ref(item),
            options,
            user,
            owner_id,
            RowRead::ById,
        )
        .await?
        .pop()
        .ok_or_else(|| ServiceError::Backend("projection returned no DTO".to_owned()))
    }

    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
        skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        // `items.Where(x => x.IsVisible(user))` (`DtoService.cs:166`).
        if let Some(user) = user.filter(|_| !skip_visibility_check) {
            let visible = self
                .library
                .filter_visible_items(items.to_vec(), user)
                .await?;
            return self
                .project(&visible, options, Some(user), owner_id, RowRead::List)
                .await;
        }
        self.project(items, options, user, owner_id, RowRead::List)
            .await
    }

    async fn get_linked_children_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        self.project(items, options, user, None, RowRead::LinkedChildren)
            .await
    }

    async fn can_download(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        Ok(can_download_file(item, row_kind(item)))
    }

    async fn can_delete(
        &self,
        item: &BaseItemEntity,
        user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        // Exactly the projection's path for `ItemFields::CanDelete`
        // (`prefetch` → `delete_facts`, `build_dto` →
        // `item_deletion::can_delete`), for this one item.
        let permissions = self
            .user_data
            .get_content_permissions(parse_user_id(&user.id)?)
            .await?;
        let facts = self
            .delete_facts(std::slice::from_ref(item), Some(user), permissions, false)
            .await?;
        Ok(crate::item_deletion::can_delete(
            item,
            row_kind(item),
            &facts,
        ))
    }

    async fn hidden_from(
        &self,
        items: &[BaseItemEntity],
        user: &UserEntity,
    ) -> Result<Vec<HiddenDetails>, ServiceError> {
        let mut all = vec![HiddenDetails::default(); items.len()];
        if let Some(page_rules) = &self.page_rules {
            let rules = page_rules.in_effect().await?;
            let hidden = self.hidden_until_watched(items, user, &rules, None);
            for (at, hidden) in hidden.await? {
                all[at] = hidden;
            }
        }
        Ok(all)
    }
}

impl FerrofinDtoService {
    /// `GetChildCountBatch` with `GetChildCount`'s fallback (v12.2
    /// `DtoService.cs:714-748,797-810`): the `ChildCount` of every folder on
    /// the page. The sources of all of them ([`Self::child_count_source_ids`])
    /// go into one count batch, and each folder sums its own. A view with no
    /// source counts its own browse instead ([`Self::view_child_count`]), as
    /// `folder.GetChildCount(user)` does.
    async fn child_count_batch(
        &self,
        items: &[BaseItemEntity],
        user: &UserEntity,
    ) -> Result<HashMap<Uuid, i32>, ServiceError> {
        let mut with_sources = Vec::new();
        let mut by_browse = Vec::new();
        for folder in items.iter().filter(|i| runtime_is_folder(i)) {
            let sources = self.child_count_source_ids(folder, user).await?;
            if sources.is_empty() {
                by_browse.push(folder);
            } else {
                with_sources.push((row_id(folder), sources));
            }
        }
        let mut distinct: Vec<Uuid> = with_sources
            .iter()
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        distinct.sort_unstable();
        distinct.dedup();
        let counts = if distinct.is_empty() {
            HashMap::new()
        } else {
            self.item_counts
                .get_child_count_batch_for(&distinct, Some(user))
                .await?
        };
        let mut out: HashMap<Uuid, i32> = with_sources
            .into_iter()
            .map(|(folder, ids)| {
                let total = ids
                    .iter()
                    .map(|id| counts.get(id).copied().unwrap_or(0))
                    .fold(0, i32::saturating_add);
                (folder, total)
            })
            .collect();
        for view in by_browse {
            if let std::collections::hash_map::Entry::Vacant(slot) = out.entry(row_id(view)) {
                slot.insert(self.view_child_count(view, user).await?);
            }
        }
        Ok(out)
    }

    /// `GetChildCountSourceIds` (v12.2 `DtoService.cs:750-795`): the folders
    /// whose children `folder`'s `ChildCount` sums.
    ///
    /// - A folder that is not a view is its own source. That includes a library,
    ///   whose `PhysicalFolderIds` upstream sums: the count batch counts a
    ///   library's physical folders and the library itself
    ///   (`library_top_parents_by_view`).
    /// - A view of an original-folder type or of `movies`/`tvshows` whose display
    ///   parent (else relational parent) is a folder and not a view stands for
    ///   that folder. Sub-views such as "Continue Watching" hang off the same
    ///   library but hold a query, so they never count the library.
    /// - A `movies`/`tvshows` view with no usable library parent (none, a
    ///   view, a missing row or a non-folder) stands for the libraries the user
    ///   grouped into it
    ///   ([`crate::item_repository::grouped_libraries`]).
    /// - Every other view has none.
    async fn child_count_source_ids(
        &self,
        folder: &BaseItemEntity,
        user: &UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let id = row_id(folder);
        if row_kind(folder) != BaseItemKind::UserView {
            return Ok(vec![id]);
        }
        let view_type = crate::user_view_repository::view_type_of(folder.data.as_deref());
        let view_type = view_type.as_deref();
        let movies_or_shows = matches!(view_type, Some("movies" | "tvshows"));
        if !movies_or_shows && !enables_original_folder(view_type) {
            return Ok(Vec::new());
        }
        if let Some(parent_id) = view_parent_id(folder).filter(|parent| *parent != id)
            && let Some(parent) = self.library.get_item_by_id(parent_id).await?
            && runtime_is_folder(&parent)
            && row_kind(&parent) != BaseItemKind::UserView
        {
            // Upstream recurses into the parent; a parent that is not a view
            // is its own source.
            return Ok(vec![parent_id]);
        }
        if movies_or_shows {
            return crate::item_repository::grouped_libraries(
                &self.db,
                &self.virtual_paths,
                user,
                view_type,
            )
            .await;
        }
        Ok(Vec::new())
    }

    /// `UserView.GetChildCount(user)`, which is `GetChildren(user, true).Count`
    /// (`UserView.cs:90-93`): how many items the view's own browse lists, for
    /// a view with no count source. Those are the Playlists view, the folders
    /// view, Live TV and a movies or TV view's sub-views.
    ///
    /// The query is what the plain `GET /Items?parentId=<view>` browse runs.
    /// A view over a playlists folder lists every playlist the user may open
    /// (`PlaylistsFolder.GetItemsInternal`, re-rooted at the user root as that
    /// browse is). Any other view runs its `UserViewBuilder` arm
    /// ([`LibraryManager::apply_user_view_builder`](ferrofin_traits::library::LibraryManager::apply_user_view_builder)),
    /// as `GetItemsInternal` does: a sub-view counts what it lists (the latest
    /// and resume views at most 50, their list's length; a genres view reads
    /// every movie or series of its library for their genres, as upstream's
    /// count does), and a view over a folder counts that folder's children.
    /// The folders and Live TV views' builders leave the query as it is.
    ///
    /// Divergence: a TV view's Next Up sub-view counts 0; upstream counts its
    /// next-up queue, which only the TV manager computes, as DTOs. TODO(parity,
    /// open work item gl-1995): count the queue here.
    ///
    /// Divergence: upstream's `UserViewBuilder` has no `livetv` case, so its
    /// Live TV view takes the default branch and lists, and counts, the
    /// children of the libraries the user grouped (none for most users).
    /// Ferrofin's browse of that view lists its channels, and the count
    /// follows the browse, so the view never reports a number its own listing
    /// does not show.
    async fn view_child_count(
        &self,
        view: &BaseItemEntity,
        user: &UserEntity,
    ) -> Result<i32, ServiceError> {
        let mut query = InternalItemsQuery {
            user: Some(Arc::new(user.clone())),
            limit: Some(0),
            enable_total_record_count: true,
            ..InternalItemsQuery::default()
        };
        let id = row_id(view);
        let parent = match view_parent_id(view).filter(|parent| *parent != id) {
            Some(parent) => self.library.get_item_by_id(parent).await?,
            None => None,
        };
        if parent.as_ref().map(row_kind).is_some_and(|kind| {
            matches!(
                kind,
                BaseItemKind::PlaylistsFolder | BaseItemKind::ManualPlaylistsFolder
            )
        }) {
            query.recursive = true;
            query.include_item_types = vec![BaseItemKind::Playlist];
            query.apply_folder_display_options = true;
        } else {
            query.parent_id = id;
            query.parent_type = Some(BaseItemKind::UserView);
            let (kind, folder_policy) = self
                .library
                .apply_user_view_builder(&mut query, view)
                .await?;
            query.parent_type = kind;
            query.apply_folder_display_options = folder_policy;
        }
        Ok(self.library.query_items(&query).await?.total_record_count)
    }

    /// The shared projection body behind [`DtoService::get_base_item_dto`] and
    /// [`DtoService::get_base_item_dtos`].
    ///
    /// `read` says how the rows were read, and so what upstream had loaded
    /// on them (see [`RowRead`]).
    async fn project(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
        read: RowRead,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        // Rows are projected as given. Only `get_base_item_dtos` filters them
        // (`IsVisible`, for a user, unless its caller skips the check). The
        // by-id read does not, as upstream's `GetBaseItemDto` does not, and
        // neither does the linked-children read.
        let at_once = reads_at_once(self.db.backend(), self.db.pool().num_idle());
        // Boxed: it holds the futures of all the page's reads.
        let mut prefetched =
            Box::pin(self.prefetch(items, options, user, owner_id, read, at_once)).await?;
        // Ids the page lists more than once (a playlist may repeat a track).
        // Their prefetched entries are read once per occurrence, so they keep
        // cloning while every unique id moves its entry out — see `take_or_clone`.
        // `row_id` parses the stored id string, so the page's ids are resolved
        // once here and reused for both the repeat check and the per-item flag.
        // A single-item page cannot repeat, and `/Items/{id}`-class requests all
        // land here through a one-element slice — so skip building the set.
        let page_ids: Vec<Uuid> = items.iter().map(row_id).collect();
        let repeated_ids: std::collections::HashSet<Uuid> = if page_ids.len() < 2 {
            std::collections::HashSet::new()
        } else {
            let mut seen = std::collections::HashSet::with_capacity(page_ids.len());
            page_ids
                .iter()
                .filter(|id| !seen.insert(**id))
                .copied()
                .collect()
        };
        // By-name related counts for the page in one grouped query per kind
        // (C# calls `SetItemByNameInfo` per item).
        let name_counts = if options.contains_field(ItemFields::ItemCounts) {
            self.name_counts_batch(items, user).await?
        } else {
            HashMap::new()
        };

        let mut out = Vec::with_capacity(items.len());
        for (item, item_id) in items.iter().zip(&page_ids) {
            let mut dto = self
                .build_dto(
                    item,
                    options,
                    user,
                    owner_id,
                    &mut prefetched,
                    repeated_ids.contains(item_id),
                )
                .await?;
            if let Some(counts) = name_counts.get(&dto.id) {
                apply_name_counts(&mut dto, counts);
            }
            // ChildCount only where the C# runtime `IsFolder` is true (see
            // `runtime_is_folder`), not where the stored column says so.
            if user.is_some()
                && options.contains_field(ItemFields::ChildCount)
                && runtime_is_folder(item)
            {
                attach_child_count(&mut dto, item, &prefetched.child_counts);
            }
            out.push(dto);
        }
        // Upstream's `DtoService` finishes a Live TV channel's DTO ITSELF
        // (v10.11.8 Emby.Server.Implementations/Dto/DtoService.cs:168-192): it
        // buckets `item is LiveTvChannel` while projecting the page and hands
        // the bucket to `LivetvManager.AddChannelInfo` at the end. That is why
        // an ordinary `GET /Items/{id}` of a channel comes back carrying its
        // channel number and currently-airing programme — the post-pass belongs
        // to projecting a channel, not to the `/LiveTv/*` routes. The `any`
        // guard keeps an ordinary page from costing a lookup.
        if let Some(live_tv) = self.live_tv.get() {
            // Two buckets, exactly as upstream keeps two: `item is LiveTvChannel`
            // and `item is LiveTvProgram` (DtoService.cs:168-192, handed over at
            // :186-192). Each `any` guard keeps an ordinary page — every page
            // that is not Live TV — from costing a lookup at all.
            if items.iter().any(|item| is_live_tv_channel(row_kind(item))) {
                live_tv.add_channel_info(&mut out, options, user).await?;
            }
            if items.iter().any(|item| is_live_tv_program(row_kind(item))) {
                live_tv
                    .add_info_to_program_dto(&mut out, options, user)
                    .await?;
            }
        }
        for dto in &mut out {
            crate::page_rules::mark_badges(dto, &prefetched.page_rules);
        }
        if let Some(user) = user {
            // Last of all, so nothing puts it back.
            let page = options.enable_user_data.then_some(out.as_slice());
            let hidden = self.hidden_until_watched(items, user, &prefetched.page_rules, page);
            for (at, hidden) in hidden.await? {
                crate::page_rules::hide_details(&mut out[at], &items[at], hidden);
            }
        }
        Ok(out)
    }

    /// What `rules` hide from `user` of the `items` they have not watched, each
    /// with its place among them. `page` is their responses, if those say what
    /// is watched.
    async fn hidden_until_watched(
        &self,
        items: &[BaseItemEntity],
        user: &UserEntity,
        rules: &[Arc<PageRules>],
        page: Option<&[BaseItemDto]>,
    ) -> Result<Vec<(usize, HiddenDetails)>, ServiceError> {
        let user_id = parse_user_id(&user.id)?;
        let rules: Vec<_> = rules
            .iter()
            .filter_map(|rules| rules.hidden.get(&user_id))
            .collect();
        if rules.is_empty() {
            return Ok(Vec::new());
        }
        // A trailer is hidden with its film, and shown once that is watched.
        let mut owners: Vec<Uuid> = items.iter().filter_map(belongs_to).collect();
        owners.sort_unstable();
        owners.dedup();
        let owners = self.rows_of(owners).await?;
        let covered: Vec<(usize, &BaseItemEntity, HiddenDetails)> = items
            .iter()
            .enumerate()
            .map(|(at, item)| {
                let owner = belongs_to(item).and_then(|id| owners.get(&id));
                let each = rules.iter().map(|rules| hidden_details(rules, item, owner));
                let all = each.fold(HiddenDetails::default(), |all, one| all | one);
                (at, owner.unwrap_or(item), all)
            })
            .filter(|(_, _, hidden)| !hidden.is_empty())
            .collect();
        if covered.is_empty() {
            return Ok(Vec::new());
        }
        // A season without an episode to watch, as one that was only announced,
        // counts as played and has no percentage.
        let is_watched = |dto: &BaseItemDto| {
            let seen = |data: &UserItemDataDto| {
                data.played && (dto.is_folder != Some(true) || data.played_percentage.is_some())
            };
            dto.user_data.as_ref().is_some_and(seen)
        };
        let on_page = |(at, item, _): &(usize, &BaseItemEntity, _)| items[*at].id == item.id;
        let watched: Vec<bool> = match page {
            Some(page) if covered.iter().all(on_page) => covered
                .iter()
                .map(|(at, _, _)| is_watched(&page[*at]))
                .collect(),
            _ => {
                let rows: Vec<_> = covered.iter().map(|(_, item, _)| (*item).clone()).collect();
                let options = DtoOptions {
                    enable_images: false,
                    add_current_program: false,
                    ..DtoOptions::with_all_fields(false)
                };
                let asked = self.project(&rows, &options, Some(user), None, RowRead::List);
                Box::pin(asked).await?.iter().map(is_watched).collect()
            }
        };
        let covered = covered.into_iter().zip(watched);
        Ok(covered
            .filter(|(_, watched)| !watched)
            .map(|((at, _, hidden), _)| (at, hidden))
            .collect())
    }

    /// The rows of the items `ids`, by id.
    async fn rows_of(&self, ids: Vec<Uuid>) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let query = InternalItemsQuery {
            item_ids: ids,
            include_owned_items: true,
            group_by_presentation_unique_key: false,
            ..InternalItemsQuery::default()
        };
        let rows = self.library.get_item_list(&query).await?;
        Ok(rows.into_iter().map(|row| (row_id(&row), row)).collect())
    }

    /// The trickplay half of the prefetch: each page video's local media
    /// source ids, in `GetMediaSources` order, and the stored rows of every
    /// one of them, read in one batch. `TrickplayManager.GetTrickplayManifest`
    /// (`TrickplayManager.cs:741-758`) lists every source of
    /// `item.GetMediaSources(false)` but the remote ones, so a version a
    /// client plays finds its previews on the DTO of the video it browsed.
    ///
    /// `versions` is the group read the page made for its `MediaSources`, when
    /// it made one; otherwise the page's videos' groups are read here, one
    /// query for a page with no versions on it.
    async fn trickplay_manifests(
        &self,
        items: &[BaseItemEntity],
        versions: Option<&crate::video_versions::VersionRows>,
    ) -> Result<
        (
            HashMap<Uuid, HashMap<i32, ferrofin_db::entities::playback::TrickplayInfoEntity>>,
            HashMap<Uuid, Vec<Uuid>>,
        ),
        ServiceError,
    > {
        let videos: Vec<&BaseItemEntity> = items
            .iter()
            .filter(|i| kinds::is_video(row_kind(i)))
            .collect();
        if videos.is_empty() {
            return Ok((HashMap::new(), HashMap::new()));
        }
        let read;
        let versions = if let Some(versions) = versions {
            versions
        } else {
            read = crate::video_versions::VersionRows::load(
                &DtoVersionReader {
                    db: &self.db,
                    media_sources: self.media_sources.as_ref(),
                },
                &videos,
            )
            .await?;
            &read
        };
        let sources: HashMap<Uuid, Vec<Uuid>> = videos
            .iter()
            .map(|video| (row_id(video), versions.local_media_source_ids(video)))
            .collect();
        let mut ids: Vec<Uuid> = sources.values().flatten().copied().collect();
        ids.sort_unstable();
        ids.dedup();
        let rows = self.trickplay.get_trickplay_resolutions_batch(&ids).await?;
        Ok((rows, sources))
    }

    /// Bulk-loads every relation `build_dto` reads for `items` — one query per
    /// relation family for the whole page instead of one (or more) per item.
    ///
    /// The reads make chains:
    ///
    /// - play state: provider ids, then user data; then the version groups, or
    ///   those a resume needs; then the user data of the versions off the page;
    /// - images: credited people, then their `Person` items, then which of
    ///   those the user may see; then the image parents; then one image read
    ///   for all of them; then the paths of the credited persons;
    /// - owners of extras, then the counts of their extras;
    /// - the version groups with their counts (`version_rows`, read once for
    ///   every chain), then, each on its own: the versions the user may see,
    ///   media streams beside attachments, trickplay;
    /// - played counts of the page's folders, then those of each folder that
    ///   batch left out, `at_once` at a time and into a map, so in any order;
    /// - permissions, then what else `CanDelete` reads; they decide whether it
    ///   reads the libraries;
    /// - every other read is a chain of its own.
    ///
    /// Up to `at_once` chains run side by side ([`reads_at_once`]), so the page
    /// takes about as long as the longest of them. With 1 they run one after
    /// the other, but for the first two on SQLite, which saves a single client
    /// up to a tenth of the time and opens no more connections.
    ///
    /// The version groups and the image parents need nothing of the reads
    /// before them in the first two chains, and wait all the same: with more
    /// reads at the start of a page, 16 clients on a PostgreSQL pool of 8 made
    /// a small read of another request take up to three quarters longer.
    ///
    /// No read holds a connection while it waits for another one: on a small
    /// pool it would wait for itself. Nothing is spawned, so an error, or a
    /// client that hangs up, ends every read.
    #[allow(clippy::too_many_lines)] // a flat list of the page's reads
    async fn prefetch(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
        read: RowRead,
        at_once: usize,
    ) -> Result<Prefetched, ServiceError> {
        use futures_util::{StreamExt as _, TryStreamExt as _};

        let providers_loaded = read != RowRead::List;
        // `GetBaseItemDto` (by id) vs `GetBaseItemDtos` (a page): only the
        // page asks the non-virtual `CanDelete(user, allCollectionFolders)`.
        let list_page = read != RowRead::ById;
        let ids: Vec<Uuid> = items.iter().map(row_id).collect();
        let extra_counts_fut = async {
            let extra_counts = if options.contains_field(ItemFields::SpecialFeatureCount)
                || options.contains_field(ItemFields::LocalTrailerCount)
            {
                let owners = self.library.get_extra_owner_ids_batch(items).await?;
                let physical: Vec<Uuid> = owners
                    .values()
                    .flatten()
                    .copied()
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                let counts = self.item_counts.get_extra_counts_batch(&physical).await?;
                owners
                    .into_iter()
                    .map(|(id, owners)| {
                        let mut total = ExtraCounts::default();
                        for owner in owners {
                            if let Some(count) = counts.get(&owner) {
                                total.special_features += count.special_features;
                                total.local_trailers += count.local_trailers;
                            }
                        }
                        (id, total)
                    })
                    .collect()
            } else {
                HashMap::new()
            };
            Ok::<_, ServiceError>(extra_counts)
        };
        let want_images =
            options.enable_images || options.contains_field(ItemFields::PrimaryImageAspectRatio);
        let want_user_data = user.is_some() && options.enable_user_data;
        let want_external_urls = options.contains_field(ItemFields::ExternalUrls);
        let want_provider_ids =
            options.contains_field(ItemFields::ProviderIds) || want_external_urls;
        // A season/episode's links come from its series' ids, and its
        // `SeriesStudio` from the same series rows, so the distinct series on
        // the page are collected once, and only when one of those fields is
        // asked for.
        let mut series_ids: Vec<Uuid> = Vec::new();
        let want_series_studio = options.contains_field(ItemFields::SeriesStudio);
        if want_external_urls || want_series_studio {
            series_ids = items
                .iter()
                .filter(|i| matches!(row_kind(i), BaseItemKind::Season | BaseItemKind::Episode))
                .filter_map(|i| i.series_id.as_deref())
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect();
            series_ids.sort_unstable();
            series_ids.dedup();
        }
        // The page's provider ids are read first, in the user-data branch:
        // a hydrated row's user-data key derives from the same rows the DTO's
        // `ProviderIds` and `ExternalUrls` show, so the page reads them once.
        // The series' ids the links are built from come in the same read
        // (gl-1390); the key ignores them, as it takes the series' from its
        // own walk whatever the fields.
        let user_data_fut = async {
            let providers = if want_provider_ids {
                let series: &[Uuid] = if want_external_urls { &series_ids } else { &[] };
                let mut wanted: Vec<Uuid> = ids.iter().chain(series).copied().collect();
                // An id bound twice (a series also on the page, a repeated
                // playlist entry) would repeat its pairs across two chunks.
                wanted.sort_unstable();
                wanted.dedup();
                self.load_provider_ids_batch(&wanted).await?
            } else {
                HashMap::new()
            };
            let user_data = if want_user_data && let Some(u) = user {
                let user_id = parse_user_id(&u.id)?;
                // Row-aware: the synthetic `Key` for an item with no stored
                // user-data row is derived from the item's metadata (C#
                // `item.GetUserDataKeys()[0]`), and the rows are already here.
                //
                // Provider ids participate in that derivation only when the
                // row's own query hydrated them — `.Include(e => e.Provider)`
                // runs for `ItemFields.ProviderIds`
                // (`ApplyNavigations`, v12.4
                // `BaseItemRepository.QueryBuilding.cs:257-260`) and
                // unconditionally in `RetrieveItem`
                // (`BaseItemRepository.Querying.cs:569`). Measured on
                // 10.11.8: the same movie's key is its guid in a plain list and
                // `tt0111161` with `Fields=ProviderIds` or by id.
                let hydrate_providers =
                    providers_loaded || options.contains_field(ItemFields::ProviderIds);
                if hydrate_providers && want_provider_ids {
                    self.user_data
                        .get_user_data_dtos_for_rows_with_providers(items, user_id, &providers)
                        .await?
                } else {
                    self.user_data
                        .get_user_data_dtos_for_rows(items, user_id, hydrate_providers)
                        .await?
                }
            } else {
                HashMap::new()
            };
            Ok::<_, ServiceError>((user_data, providers))
        };
        let people_fut = async {
            if options.contains_field(ItemFields::People) {
                // Only the items that support people (`DtoService.cs:253`); the
                // rest answer an empty list, as `GetPeople(item)` does.
                let people_ids: Vec<Uuid> = items
                    .iter()
                    .filter(|item| kinds::supports_people(row_kind(item)))
                    .map(row_id)
                    .collect();
                self.library.get_people_batch(&people_ids).await
            } else {
                Ok(HashMap::new())
            }
        };
        let locked_fields_fut = async {
            if options.contains_field(ItemFields::Settings) {
                self.library.get_locked_fields_batch(&ids).await
            } else {
                Ok(HashMap::new())
            }
        };
        // The page ids that can actually own media sources. A folder or a
        // by-name item (person, genre, studio, …) owns no stream, chapter,
        // trickplay or alternate-version row, so asking for them is four
        // guaranteed-empty round trips — the whole cost of an all-fields
        // `/Library/MediaFolders`, `/Items/{id}/Ancestors` or `/Persons` page,
        // where upstream pays nothing because a C# `Folder` has no streams to
        // begin with. A mixed page still asks, just with the folders left out.
        let media_ids: Vec<Uuid> = items
            .iter()
            .filter(|i| kinds::has_media_sources(row_kind(i)))
            .map(row_id)
            .collect();
        // Every row the page's version groups reach (`Video.
        // GetAllItemsForMediaSources`): the versions pointing at a page item,
        // the primary of a page item that is a version (up its pointer
        // chain, and that primary's versions) and the versions of each
        // version, level by level — so each item's sources build without a
        // per-item query; their streams join the stream batch below. One
        // query for a page with no versions on it, as before; the others run
        // only when the page holds a version or a group.
        let want_sources = options.contains_field(ItemFields::MediaSources);
        // Read once, by whichever of the reads that need it comes first.
        let version_groups = tokio::sync::OnceCell::new();
        let version_rows = || {
            version_groups.get_or_try_init(|| async {
                let mut versions = if want_sources && !media_ids.is_empty() {
                    let media_rows: Vec<&BaseItemEntity> = items
                        .iter()
                        .filter(|i| kinds::has_media_sources(row_kind(i)))
                        .collect();
                    crate::video_versions::VersionRows::load(
                        &DtoVersionReader {
                            db: &self.db,
                            media_sources: self.media_sources.as_ref(),
                        },
                        &media_rows,
                    )
                    .await?
                } else {
                    crate::video_versions::VersionRows::default()
                };
                // `MediaSourceCount` needs only HOW MANY versions each page video has:
                // the full rows above when the page asked for the sources anyway,
                // otherwise one count over the partial `PrimaryVersionId` index — the
                // grid pages ask for the count without the sources, and reading every
                // alternate's 72 columns to count them was measurable there. A page
                // item that is itself an alternate counts its PRIMARY's versions
                // (Video.cs:255-280), so those primaries are counted too; the full
                // read never covers them.
                let mut alternate_counts: HashMap<Uuid, usize> = media_ids
                    .iter()
                    .map(|id| (*id, versions.version_count(*id)))
                    .filter(|(_, count)| *count > 0)
                    .collect();
                if options.contains_field(ItemFields::MediaSourceCount) {
                    let mut count_ids: Vec<Uuid> = items
                        .iter()
                        .filter(|i| kinds::is_video(row_kind(i)))
                        .filter_map(|i| i.primary_version_id.as_deref())
                        .filter_map(|p| Uuid::parse_str(p).ok())
                        .collect();
                    if !want_sources {
                        count_ids.extend(
                            items
                                .iter()
                                .filter(|i| kinds::is_video(row_kind(i)))
                                .map(row_id),
                        );
                    }
                    count_ids.sort_unstable();
                    count_ids.dedup();
                    if !count_ids.is_empty() {
                        let stored: Vec<String> =
                            count_ids.iter().copied().map(guid_to_db).collect();
                        for (primary, count) in self.db.alternate_version_counts(&stored).await? {
                            if let (Ok(primary), Ok(count)) =
                                (Uuid::parse_str(&primary), usize::try_from(count))
                            {
                                alternate_counts.insert(primary, count);
                            }
                        }
                    }
                }
                // `MediaSourceCount` for a user counts only the versions they may see
                // (`GetAllVersions().Count(v => v.Id == video.Id ||
                // v.IsVisibleStandalone(user))`, DtoService.cs:1430-1444), so a page
                // that asked for the count alone reads the groups of the videos that
                // have versions — none on a page without them.
                if !want_sources
                    && user.is_some()
                    && options.contains_field(ItemFields::MediaSourceCount)
                {
                    let grouped: Vec<&BaseItemEntity> = items
                        .iter()
                        .filter(|i| kinds::is_video(row_kind(i)))
                        .filter(|i| {
                            let primary = i
                                .primary_version_id
                                .as_deref()
                                .and_then(|p| Uuid::parse_str(p).ok())
                                .unwrap_or_else(|| row_id(i));
                            alternate_counts.get(&primary).is_some_and(|c| *c > 0)
                        })
                        .collect();
                    if !grouped.is_empty() {
                        versions = crate::video_versions::VersionRows::load(
                            &DtoVersionReader {
                                db: &self.db,
                                media_sources: self.media_sources.as_ref(),
                            },
                            &grouped,
                        )
                        .await?;
                    }
                }
                Ok::<_, ServiceError>((versions, alternate_counts))
            })
        };
        // `GetStaticMediaSources`' per-user filter (`MediaSourceManager.cs:
        // 397-403`, `GetItemById(id, user) is not null`) and `MediaSourceCount`'s
        // `IsVisibleStandalone(user)`: the versions the user may open, as one
        // batched standalone-visibility pass over every version the page
        // reaches. Only for a user, only when the page holds a version group.
        let version_visible_fut = async {
            let (versions, _) = version_rows().await?;
            let version_visible = match user {
                Some(user) if versions.ids().next().is_some() => {
                    let ids: Vec<Uuid> = versions.ids().collect();
                    Some(
                        self.library
                            .get_visible_item_ids(&ids, user)
                            .await?
                            .into_iter()
                            .collect::<std::collections::HashSet<Uuid>>(),
                    )
                }
                _ => None,
            };
            Ok::<_, ServiceError>(version_visible)
        };
        // `GetResumeUserDataBatch` (DtoService.cs:176-180): with a user and
        // user data, a page video that is no version itself takes its
        // completion from the version played last. Its group is in
        // `versions` when the page read them (for the sources, or for a
        // user's `MediaSourceCount`); otherwise one read for the page's
        // videos finds the groups — none on a page without a video.
        let resume_candidates: Vec<&BaseItemEntity> = match user {
            Some(_) if options.enable_user_data => items
                .iter()
                .filter(|i| kinds::is_video(row_kind(i)) && i.primary_version_id.is_none())
                .collect(),
            _ => Vec::new(),
        };
        let resume_versions_fut = async {
            let resume_versions = if resume_candidates.is_empty()
                || want_sources
                || options.contains_field(ItemFields::MediaSourceCount)
            {
                None
            } else {
                Some(
                    crate::video_versions::VersionRows::load(
                        &DtoVersionReader {
                            db: &self.db,
                            media_sources: self.media_sources.as_ref(),
                        },
                        &resume_candidates,
                    )
                    .await?,
                )
            };
            Ok::<_, ServiceError>(resume_versions)
        };
        let play_state_fut = async {
            let (user_data, provider_rows) = user_data_fut.await?;
            let (versions, _) = version_rows().await?;
            let resume_versions = resume_versions_fut.await?;
            let groups = resume_versions.as_ref().unwrap_or(versions);
            // `SetAlternateVersionResumeStates` and `GetResumeUserDataBatch`: the
            // user data of every version on or reached from the page, and only
            // when the page holds a version group. With the sources, the version
            // the user is part-way through leads them.
            //
            // Both ask `GetUserDataBatch`, which answers the page's own items from
            // the cache the page's batch filled moments before
            // (`UserDataManager.cs:204-207`, filled at :216 and :256;
            // `DtoService.cs:171-180`), so a page item's data here is the page's
            // own; only the versions off the page are read. Both use only the
            // play state (`VersionResumeData.ApplyTo`, `SelectMostRecentlyPlayed`),
            // which a never-written row does not have, so the read keeps just the
            // rows the user stored.
            let version_user_data = match user {
                Some(user)
                    if (want_sources || !resume_candidates.is_empty())
                        && groups.ids().next().is_some() =>
                {
                    // With the sources, every media row on the page and every
                    // version read, since a group's winner may be the queried video
                    // itself. Without them, only what `resume_user_data` reads: the
                    // whole group of each candidate that has one. A video standing
                    // alone is never asked about.
                    let mut wanted: Vec<Uuid> = if want_sources {
                        media_ids.iter().copied().chain(groups.ids()).collect()
                    } else {
                        resume_candidates
                            .iter()
                            .map(|item| groups.all_version_ids(item))
                            .filter(|group| group.len() > 1)
                            .flatten()
                            .collect()
                    };
                    wanted.sort_unstable();
                    wanted.dedup();
                    let mut found: HashMap<Uuid, ferrofin_model::dto::UserItemDataDto> =
                        HashMap::with_capacity(wanted.len());
                    let mut off_page: Vec<Uuid> = Vec::new();
                    for id in wanted {
                        match user_data.get(&id) {
                            Some(data) => {
                                found.insert(id, data.clone());
                            }
                            None => off_page.push(id),
                        }
                    }
                    if !off_page.is_empty() {
                        found.extend(
                            self.user_data
                                .get_stored_user_data_batch(&off_page, parse_user_id(&user.id)?)
                                .await?,
                        );
                    }
                    found
                }
                _ => HashMap::new(),
            };
            let version_resume: HashMap<Uuid, crate::video_versions::VersionResumeData> =
                if version_user_data.is_empty() {
                    HashMap::new()
                } else {
                    resume_candidates
                        .iter()
                        .filter_map(|item| {
                            crate::video_versions::resume_user_data(groups, item, |id| {
                                version_user_data.get(&id)
                            })
                            .map(|resume| (row_id(item), resume))
                        })
                        .collect()
                };
            Ok::<_, ServiceError>((user_data, provider_rows, version_user_data, version_resume))
        };
        // `GetStaticMediaSources(item, true, user)`'s per-user tail
        // (`MediaSourceManager.cs:397-421`, reached from `DtoService.cs:410`)
        // reads, per item, the user's remembered streams and the item's
        // inherited original language, and the user's permissions: here one
        // read each for the whole page, and none without a user or the field.
        // A Live TV channel takes the permissions but never a remembered
        // stream (`EnableRememberingTrackSelections` is false for it).
        let sourced = items.iter().filter(|i| {
            let kind = row_kind(i);
            kinds::is_video(kind) || kinds::is_audio(kind) || is_live_tv_channel(kind)
        });
        let remembered_fut = async {
            let remembered = match user {
                Some(user) if want_sources && sourced.clone().next().is_some() => {
                    let user_id = parse_user_id(&user.id)?;
                    let videos: Vec<&BaseItemEntity> = sourced
                        .filter(|i| !is_live_tv_channel(row_kind(i)))
                        .filter(|i| i.media_type.as_deref().unwrap_or("Video") == "Video")
                        .collect();
                    let mut video_ids: Vec<Uuid> = videos.iter().map(|i| row_id(i)).collect();
                    video_ids.sort_unstable();
                    video_ids.dedup();
                    let mut series_ids: Vec<Uuid> = videos
                        .iter()
                        .filter(|i| i.original_language.is_none())
                        .filter(|i| row_kind(i) == BaseItemKind::Episode)
                        .filter_map(|i| i.series_id.as_deref())
                        .filter_map(|id| Uuid::parse_str(id).ok())
                        .collect();
                    series_ids.sort_unstable();
                    series_ids.dedup();
                    let remembered = async {
                        if video_ids.is_empty() {
                            Ok(HashMap::new())
                        } else {
                            self.user_data
                                .get_stream_default_data_batch(&video_ids, user_id)
                                .await
                        }
                    };
                    tokio::try_join!(
                        remembered,
                        self.load_series_original_languages(&series_ids),
                        self.user_data.get_playback_permissions(user_id),
                    )?
                }
                _ => (HashMap::new(), HashMap::new(), None),
            };
            Ok::<_, ServiceError>(remembered)
        };
        // The heavy per-item relations, bulk-loaded once for the page when their
        // field is requested (an all-fields list DTO otherwise fans out a query
        // per item for each).
        let want_streams = options.contains_field(ItemFields::MediaStreams)
            || options.contains_field(ItemFields::MediaSources);
        let streams_fut = async {
            let (versions, _) = version_rows().await?;
            // Only the items that can HAVE a media source are asked for one, and an
            // alternate version is read alongside the primary it belongs to.
            let stream_ids: Vec<Uuid> = if media_ids.is_empty() {
                Vec::new()
            } else {
                let mut ids: Vec<Uuid> = media_ids.iter().copied().chain(versions.ids()).collect();
                ids.sort_unstable();
                ids.dedup();
                ids
            };
            // A source lists its attachments too (C# `MediaAttachments =
            // MediaSourceManager.GetMediaAttachments(item.Id)` on every static source);
            // both relations load concurrently so `MediaSources` costs one round-trip.
            let want_attachments = options.contains_field(ItemFields::MediaSources);
            tokio::try_join!(
                async {
                    if want_streams && !stream_ids.is_empty() {
                        self.media_sources
                            .get_media_streams_batch(&stream_ids)
                            .await
                    } else {
                        Ok(HashMap::new())
                    }
                },
                async {
                    if want_attachments && !stream_ids.is_empty() {
                        self.media_sources
                            .get_media_attachments_batch(&stream_ids)
                            .await
                    } else {
                        Ok(HashMap::new())
                    }
                }
            )
        };
        let series_display_order_fut = async {
            if want_external_urls {
                self.load_series_display_order(&series_ids).await
            } else {
                Ok(HashMap::new())
            }
        };
        let series_studios_fut = async {
            if want_series_studio {
                self.load_series_studios(&series_ids).await
            } else {
                Ok(HashMap::new())
            }
        };
        // A photo's album is its parent row. Collect the distinct parents of
        // the page's photos and name them in one query — none at all for a page
        // with no photos on it.
        let mut album_ids: Vec<Uuid> = items
            .iter()
            .filter(|i| row_kind(i) == BaseItemKind::Photo)
            .filter_map(|i| i.parent_id.as_deref())
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        album_ids.sort_unstable();
        album_ids.dedup();
        // Every credited person resolved to its by-name Person item, and the
        // ids whose images the projection will want.
        let images_fut = async {
            let people = people_fut.await?;
            let (person_image_ids, person_ids_by_name) = if options
                .contains_field(ItemFields::People)
            {
                // Resolve each distinct credit NAME to its by-name Person item
                // (C# AttachPeople: `People[].Id` is the per-name item id, the
                // one favorites are written against — never the per-credit
                // `Peoples` row id, which fragments a person across types).
                // One lookup per distinct spelling, not one per credit per item,
                // and not one per clean name: `GetPerson` reads each spelling's
                // own item. `slot_by_name` maps every RAW spelling to its slot,
                // so the projection can look the id up by the stored string.
                let mut names: Vec<String> = Vec::new();
                let mut slot_by_name: HashMap<String, usize> = HashMap::new();
                for person in people.values().flatten() {
                    if !slot_by_name.contains_key(person.name.as_str()) {
                        slot_by_name.insert(person.name.clone(), names.len());
                        names.push(person.name.clone());
                    }
                }
                // The id is the ONLY thing this resolution needs, so it asks for the
                // id — not the row. Materializing a full `BaseItemEntity` per
                // credited name was the single most expensive statement on an
                // all-fields page (hundreds of 72-column rows decoded and dropped).
                let resolved = match self
                    .library
                    .get_named_item_ids(ferrofin_model::data::BaseItemKind::Person, &names)
                    .await
                {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        // C# `AttachPeople` logs each failed `GetPerson` and
                        // leaves its credits out.
                        tracing::error!(%error, "person lookup failed; leaving the page's credits out");
                        Vec::new()
                    }
                };
                let mut id_by_slot: Vec<Option<Uuid>> = vec![None; names.len()];
                let mut person_ids: Vec<Uuid> = Vec::new();
                for (slot, resolved_id) in resolved.into_iter().enumerate() {
                    if let Some(id) = resolved_id
                        && let Some(entry) = id_by_slot.get_mut(slot)
                    {
                        *entry = Some(id);
                        person_ids.push(id);
                    }
                }
                let mut by_name: HashMap<String, Uuid> = slot_by_name
                    .into_iter()
                    .filter_map(|(name, slot)| {
                        id_by_slot.get(slot).copied().flatten().map(|id| (name, id))
                    })
                    .collect();
                // C# `.Where(i => user is null || i!.IsVisible(user))`: a person the
                // user may not see leaves the credits. `Person.IsVisible` is the
                // parental check with the allowed tags skipped.
                if let Some(user) = user
                    && !person_ids.is_empty()
                {
                    // A failed check leaves the credits out, as a failed lookup
                    // does above: failing open would show persons the user may
                    // not see.
                    let allowed: std::collections::HashSet<Uuid> = match self
                        .library
                        .get_parentally_allowed_item_ids(&person_ids, user)
                        .await
                    {
                        Ok(allowed) => allowed.into_iter().collect(),
                        Err(error) => {
                            tracing::error!(
                                %error,
                                "person visibility check failed; leaving the page's credits out"
                            );
                            std::collections::HashSet::new()
                        }
                    };
                    person_ids.retain(|id| allowed.contains(id));
                    by_name.retain(|_, id| allowed.contains(id));
                }
                (person_ids, by_name)
            } else {
                (Vec::new(), HashMap::new())
            };

            // The parents whose images the page borrows (C# `AddInheritedImages`
            // and the Episode/Season/Audio parent blocks) — resolved before the
            // image read so their rows ride in the same query.
            let image_parents = self.load_image_parents(items, options, owner_id).await?;

            // The one image read: the page's own rows (when images are wanted) plus
            // every credited person's row and every image-display parent.
            // `person_images`/`parent_images` keep their own copies because a page
            // item drains its own entry as it projects.
            let mut image_ids: Vec<Uuid> = if want_images { ids.clone() } else { Vec::new() };
            image_ids.extend(person_image_ids.iter().copied());
            image_ids.extend(image_parents.image_ids.iter().copied());
            let fetched_images = if image_ids.is_empty() {
                HashMap::new()
            } else {
                self.load_images_batch(&image_ids).await?
            };
            let person_images: HashMap<Uuid, Vec<ItemImageInfo>> = person_image_ids
                .iter()
                .filter_map(|id| fetched_images.get(id).map(|rows| (*id, rows.clone())))
                .collect();
            // A credit's `PrimaryImageTag` hashes the person's own `Path`
            // (`%MetadataPath%/People/…`, expanded), which the id resolution above
            // does not read: one narrow read of the credited persons that have a
            // Primary image, and none when no credit is tagged.
            let tagged_persons: Vec<String> = person_images
                .iter()
                .filter(|(_, images)| images.iter().any(|i| i.image_type == ImageType::Primary))
                .map(|(id, _)| guid_to_db(*id))
                .collect();
            let person_paths: HashMap<Uuid, String> = if tagged_persons.is_empty() {
                HashMap::new()
            } else {
                self.db
                    .image_parent_rows(&tagged_persons)
                    .await?
                    .into_iter()
                    .filter_map(|row| {
                        let id = Uuid::parse_str(&row.id).ok()?;
                        let path = row.path?;
                        Some((id, self.virtual_paths.expand_cow(&path).into_owned()))
                    })
                    .collect()
            };
            let parent_images: HashMap<Uuid, Vec<ItemImageInfo>> = image_parents
                .image_ids
                .iter()
                .filter_map(|id| fetched_images.get(id).map(|rows| (*id, rows.clone())))
                .collect();
            // With images switched off the page keeps none — only the cast art the
            // People field asked for, exactly as when these were two reads.
            let images = if want_images {
                fetched_images
            } else {
                HashMap::new()
            };
            Ok::<_, ServiceError>((
                people,
                person_ids_by_name,
                image_parents,
                person_images,
                person_paths,
                parent_images,
                images,
            ))
        };
        // Studio/genre/artist ids for every name on the page in one query. Collect
        // exactly what the attach steps resolve: studios/genres only when their
        // field is requested, artists/album-artists only for the kinds that carry
        // artist fields — so a prefetched miss never wrongly nils a real id.
        let by_names_fut = async {
            // Dedup by the RAW name first, borrowing from the rows, so each
            // distinct name is cleaned exactly once for the whole page (the
            // projection then reads those cleans back out of `clean_values`
            // instead of recomputing them per name per item).
            let mut wanted: std::collections::HashSet<(BaseItemKind, &str)> =
                std::collections::HashSet::new();
            let want_studios = options.contains_field(ItemFields::Studios);
            let want_genres = options.contains_field(ItemFields::Genres);
            for item in items {
                if want_studios {
                    wanted.extend(
                        split_multi_str(item.studios.as_deref()).map(|n| (BaseItemKind::Studio, n)),
                    );
                }
                if want_genres {
                    let kind = genre_kind(item);
                    wanted.extend(split_multi_str(item.genres.as_deref()).map(|n| (kind, n)));
                }
                if kinds::has_artist_fields(row_kind(item)) {
                    let artist = |n| (BaseItemKind::MusicArtist, n);
                    wanted.extend(split_multi_str(item.artists.as_deref()).map(artist));
                    wanted.extend(split_multi_str(item.album_artists.as_deref()).map(artist));
                }
                // `SetMusicVideoProperties`: the `MusicAlbum` named like the
                // music video's album.
                if row_kind(item) == BaseItemKind::MusicVideo
                    && let Some(album) = item.album.as_deref().filter(|a| !a.is_empty())
                {
                    wanted.insert((BaseItemKind::MusicAlbum, album));
                }
            }
            let mut clean_values: HashMap<String, String> = HashMap::new();
            let mut pairs: Vec<(BaseItemKind, String)> = Vec::with_capacity(wanted.len());
            for (kind, name) in wanted {
                let clean = if let Some(clean) = clean_values.get(name) {
                    clean.clone()
                } else {
                    let clean = crate::text_util::get_clean_value(name);
                    clean_values.insert(name.to_owned(), clean.clone());
                    clean
                };
                pairs.push((kind, clean));
            }
            Ok::<_, ServiceError>((self.resolve_by_name_ids(&pairs).await?, clean_values))
        };
        let chapters_fut = async {
            if options.contains_field(ItemFields::Chapters) && !media_ids.is_empty() {
                self.chapters.get_chapters_batch(&media_ids).await
            } else {
                Ok(HashMap::new())
            }
        };
        let trickplay_fut = async {
            if options.contains_field(ItemFields::Trickplay) {
                let versions = if want_sources {
                    Some(&version_rows().await?.0)
                } else {
                    None
                };
                self.trickplay_manifests(items, versions).await
            } else {
                Ok((HashMap::new(), HashMap::new()))
            }
        };
        // Child counts for the page's folders in one batch (C# prefetches the
        // same way before `AttachUserSpecificInfo`, which is user-gated).
        let child_counts_fut = async {
            match user {
                Some(user) if options.contains_field(ItemFields::ChildCount) => {
                    self.child_count_batch(items, user).await
                }
                _ => Ok(HashMap::new()),
            }
        };
        // `Folder.LinkedChildren.Length` for the three kinds whose ChildCount
        // shortcut reads it. Behind `any(...)` so an ordinary page pays nothing,
        // and behind the user gate because `AttachUserSpecificInfo` — where the
        // shortcut lives — only runs for a user.
        let linked_child_counts_fut = async {
            let shortcut_ids: Vec<Uuid> = if user.is_some() {
                items
                    .iter()
                    .filter(|i| {
                        matches!(
                            row_kind(i),
                            BaseItemKind::MusicAlbum
                                | BaseItemKind::Season
                                | BaseItemKind::Playlist
                        )
                    })
                    .map(row_id)
                    .collect()
            } else {
                Vec::new()
            };
            if shortcut_ids.is_empty() {
                Ok(HashMap::new())
            } else {
                self.item_counts
                    .get_linked_children_count_batch(&shortcut_ids)
                    .await
            }
        };
        // Played/total leaf counts for the page's folders in one pass, so folder
        // UserData can carry UnplayedItemCount (C# AttachUserSpecificInfo folder branch).
        let played_counts_fut = async {
            let played_counts = match user {
                Some(user) if options.enable_user_data => {
                    // The folders whose `UserData` reads the counts: v12.2 batches
                    // `SupportsUserDataFromChildren && (SupportsPlayedStatus ||
                    // RecursiveItemCount)` (DtoService.cs:207-209), the guards the
                    // fill site applies. A music artist supports no played status,
                    // so an artists page without `RecursiveItemCount` counts
                    // nothing — batched anyway, the plain `/Artists` list paid two
                    // closure counts over every artist and dropped them.
                    let counted = |i: &&BaseItemEntity| {
                        let kind = row_kind(i);
                        runtime_is_folder(i)
                            && !matches!(
                                kind,
                                BaseItemKind::CollectionFolder | BaseItemKind::UserView
                            )
                            && kinds::supports_user_data_from_children(kind)
                            && (kinds::supports_played_status(
                                kind,
                                parse_media_type(i.media_type.as_deref()),
                            ) || options.contains_field(ItemFields::RecursiveItemCount))
                    };
                    let folder_ids: Vec<Uuid> = items.iter().filter(counted).map(row_id).collect();
                    // Only a page has a batch: `GetBaseItemDto` (by id) passes none
                    // (v12.2 DtoService.cs:319-321), so `AttachUserSpecificInfo`
                    // takes `GetUserDataDto` (:629-633) and the folder counts per
                    // item below.
                    let mut counts = if folder_ids.is_empty() || !list_page {
                        HashMap::new()
                    } else {
                        self.item_counts
                            .get_played_and_total_count_batch(&folder_ids, user)
                            .await?
                    };
                    // `Folder.FillUserDataDtoValues` (v12.2 Folder.cs:2032-2060)
                    // counts a folder with no batch entry (0/0 on a page, or read by
                    // id) per item, behind the same guards: through its links when
                    // it has any, else through its descendants.
                    let mut unbatched: Vec<Uuid> = items
                        .iter()
                        .filter(counted)
                        .map(row_id)
                        .filter(|id| !counts.contains_key(id))
                        .collect();
                    if !unbatched.is_empty() {
                        let linked = self
                            .item_counts
                            .get_linked_children_count_batch(&unbatched)
                            .await?;
                        let mut query = ferrofin_traits::options::InternalItemsQuery::default();
                        query.set_user(Arc::new(user.clone()));
                        // Resolved once for every folder below.
                        let query = crate::query_restrictions::resolve(&self.db, &query)
                            .await?
                            .unwrap_or(query);
                        unbatched.sort_unstable();
                        unbatched.dedup(); // repeated on the page
                        let (query, linked) = (&query, &linked);
                        let each = unbatched.into_iter().map(|id| async move {
                            let c = if linked.contains_key(&id) {
                                self.item_counts
                                    .get_played_and_total_count_from_linked_children(query, id)
                                    .await?
                            } else {
                                self.item_counts
                                    .get_played_and_total_count(query, id)
                                    .await?
                            };
                            Ok::<_, ServiceError>((id, c))
                        });
                        let one_by_one: Vec<_> = futures_util::stream::iter(each)
                            .buffer_unordered(at_once)
                            .try_collect()
                            .await?;
                        counts.extend(one_by_one);
                    }
                    counts
                }
                _ => HashMap::new(),
            };
            Ok::<_, ServiceError>(played_counts)
        };
        // Subtitle presence for the page's videos — C# emits `HasSubtitles` on
        // every video DTO regardless of `ItemFields`.
        let video_ids: Vec<Uuid> = items
            .iter()
            .filter(|i| kinds::is_video(row_kind(i)))
            .map(row_id)
            .collect();
        let subtitled_fut = async {
            if want_streams || video_ids.is_empty() {
                return Ok(Vec::new());
            }
            // No stream fields requested, so nothing is bulk-loaded to read.
            self.media_sources
                .get_item_ids_with_subtitles(&video_ids)
                .await
        };
        // Lyric presence for the page's audio — `if (item is Audio audio)
        // dto.HasLyrics = audio.GetMediaStreams().Any(s => s.Type ==
        // MediaStreamType.Lyric);` (v10.11.8 Emby.Server.Implementations/Dto/
        // DtoService.cs:308-311). Emitted whether or not the caller asked for
        // stream fields, and unlike `HasSubtitles` emitted as `false` too —
        // Ferrofin omitted the key entirely on every audio row. `AudioBook :
        // Audio` upstream and a `MusicVideo` is a `Video`, so the predicate is
        // `kinds::is_audio`. Same two-branch shape as `has_subtitles` — read
        // the streams already in hand when a stream field was asked for, and
        // fall back to the ids-only probe when none was.
        let audio_ids: Vec<Uuid> = items
            .iter()
            .filter(|i| kinds::is_audio(row_kind(i)))
            .map(row_id)
            .collect();
        let with_lyrics_fut = async {
            if want_streams || audio_ids.is_empty() {
                return Ok(Vec::new());
            }
            self.media_sources
                .get_item_ids_with_lyrics(&audio_ids)
                .await
        };
        // One permissions read gates the whole page's CanDelete/CanDownload/PlayAccess
        // (C# `BaseItem` permission methods per item), and
        // CanDelete's other inputs are read once for the page too.
        let permissions_fut = async {
            let content_permissions = match user {
                Some(user)
                    if options.contains_field(ItemFields::CanDelete)
                        || options.contains_field(ItemFields::CanDownload)
                        || options.contains_field(ItemFields::PlayAccess) =>
                {
                    self.user_data
                        .get_content_permissions(parse_user_id(&user.id)?)
                        .await?
                }
                _ => None,
            };
            let delete_facts = if options.contains_field(ItemFields::CanDelete) {
                self.delete_facts(items, user, content_permissions.clone(), list_page)
                    .await?
            } else {
                crate::item_deletion::DeleteFacts::default()
            };
            Ok::<_, ServiceError>((content_permissions, delete_facts))
        };
        // Read once a page: `delete_facts` has it when `CanDelete` is asked for.
        let active_recordings_fut = async {
            if options.contains_field(ItemFields::CanDelete) {
                Ok(std::collections::HashSet::new())
            } else {
                self.active_recordings(items).await
            }
        };
        // More than one at once: all chains are joined, and each waits for a
        // place. Else they are awaited in turn, the first two joined on SQLite.
        let places = tokio::sync::Semaphore::new(at_once);
        let join_two = matches!(self.db.backend(), sql::Backend::Sqlite);
        macro_rules! run {
            ($first:expr, $second:expr; $($chain:expr),+ $(,)?) => {
                if at_once > 1 {
                    run!(placed $first, $second, $($chain),+)
                } else {
                    let (first, second) = if join_two {
                        tokio::try_join!($first, $second)?
                    } else {
                        ($first.await?, $second.await?)
                    };
                    (first, second, $($chain.await?),+)
                }
            };
            (placed $($chain:expr),+) => {
                tokio::try_join!($(async {
                    let _place = places.acquire().await;
                    $chain.await
                }),+)?
            };
        }
        let (
            (user_data, provider_rows, version_user_data, version_resume),
            (
                people,
                person_ids_by_name,
                image_parents,
                person_images,
                person_paths,
                parent_images,
                images,
            ),
            locked_fields,
            extra_counts,
            version_visible,
            (remembered_streams, series_original_languages, playback_permissions),
            (media_streams, media_attachments),
            series_display_order,
            series_studios,
            photo_album_names,
            (by_name_ids, clean_values),
            chapters,
            (trickplay, trickplay_sources),
            child_counts,
            linked_child_counts,
            played_counts,
            subtitled,
            with_lyrics,
            (content_permissions, delete_facts),
            active_recordings,
        ) = run!(
            play_state_fut,
            images_fut;
            locked_fields_fut,
            extra_counts_fut,
            version_visible_fut,
            remembered_fut,
            streams_fut,
            series_display_order_fut,
            series_studios_fut,
            self.load_photo_album_names(&album_ids),
            by_names_fut,
            chapters_fut,
            trickplay_fut,
            child_counts_fut,
            linked_child_counts_fut,
            played_counts_fut,
            subtitled_fut,
            with_lyrics_fut,
            permissions_fut,
            active_recordings_fut,
        );
        let (versions, alternate_counts) = version_groups
            .into_inner()
            .ok_or_else(|| ServiceError::backend("the page's versions were not read"))?;
        // An id listed here is another page item's alternate, so its streams are
        // read while projecting that item — it cannot be drained by its own.
        let alt_referenced: std::collections::HashSet<Uuid> = versions.ids().collect();
        let provider_ids = provider_id_maps(provider_rows);
        // The series' ids were read with the page's own; copied apart, since
        // projecting a series on the page takes its entry out of `provider_ids`.
        let series_provider_ids = if want_external_urls {
            series_ids
                .iter()
                .filter_map(|id| Some((*id, provider_ids.get(id)?.clone())))
                .collect()
        } else {
            HashMap::new()
        };
        let has_subtitles: std::collections::HashSet<Uuid> = if video_ids.is_empty() {
            std::collections::HashSet::new()
        } else if want_streams {
            // The page's streams are already in hand (they cover every page id,
            // videos included), so the answer is a scan of what was read rather
            // than a second round trip — that ids-only query was the costliest
            // statement on the /Items/Suggestions page after the page query
            // itself (0.47 ms of a 3.8 ms request).
            video_ids
                .iter()
                .copied()
                .filter(|id| {
                    media_streams.get(id).is_some_and(|streams| {
                        streams.iter().any(|s| {
                            s.stream_type == ferrofin_model::entities::MediaStreamType::Subtitle
                        })
                    })
                })
                .collect()
        } else {
            subtitled.into_iter().collect()
        };
        let has_lyrics: std::collections::HashSet<Uuid> = if audio_ids.is_empty() {
            std::collections::HashSet::new()
        } else if want_streams {
            // The page's streams are already in hand — read them instead of
            // paying a second round trip (same reasoning as `has_subtitles`).
            audio_ids
                .iter()
                .copied()
                .filter(|id| {
                    media_streams.get(id).is_some_and(|streams| {
                        streams.iter().any(|s| {
                            s.stream_type == ferrofin_model::entities::MediaStreamType::Lyric
                        })
                    })
                })
                .collect()
        } else {
            with_lyrics.into_iter().collect()
        };
        let active_recordings = if options.contains_field(ItemFields::CanDelete) {
            delete_facts.active_recordings.clone()
        } else {
            active_recordings
        };
        // `GetMappedPath` maps the `Path` field and the static sources through
        // the configured substitutions: read them once for the page.
        let path_substitutions = match &self.configuration {
            Some(configuration)
                if options.contains_field(ItemFields::Path)
                    || options.contains_field(ItemFields::MediaSources) =>
            {
                configuration
                    .configuration()
                    .await?
                    .path_substitutions
                    .clone()
            }
            _ => Vec::new(),
        };
        let page_rules = match &self.page_rules {
            Some(page_rules) => page_rules.in_effect().await?,
            None => Vec::new(),
        };
        Ok(Prefetched {
            extra_counts,
            path_substitutions,
            page_rules,
            images,
            user_data,
            media_streams,
            media_attachments,
            provider_ids,
            series_display_order,
            photo_album_names,
            series_provider_ids,
            series_studios,
            locked_fields,
            people,
            person_images,
            person_paths,
            by_name_ids,
            clean_values,
            by_name_identity: self.by_name_identity.clone(),
            chapters,
            trickplay,
            trickplay_sources,
            child_counts,
            linked_child_counts,
            played_counts,
            versions,
            version_visible,
            version_user_data,
            version_resume,
            remembered_streams,
            series_original_languages,
            playback_permissions,
            alternate_counts,
            has_subtitles,
            has_lyrics,
            content_permissions,
            delete_facts,
            active_recordings,
            person_ids_by_name,
            image_parents,
            parent_images,
            alt_referenced,
        })
    }

    /// What the page's `CanDelete` reads besides each row
    /// ([`crate::item_deletion::can_delete`]): the user and their
    /// permissions, the page's playlists' owners, the files recordings are
    /// writing, and — only when the user's "Allow media deletion from" list
    /// decides — each item's libraries.
    ///
    /// The same facts answer [`DtoService::can_delete`] for one item, which
    /// is what makes the delete endpoints agree with a single item's DTO.
    /// `list_page` marks a page (`GetBaseItemDtos`), where upstream skips the
    /// playlist override ([`crate::item_deletion::DeleteFacts::list_page`]).
    async fn delete_facts(
        &self,
        items: &[BaseItemEntity],
        user: Option<&UserEntity>,
        permissions: Option<ContentPermissions>,
        list_page: bool,
    ) -> Result<crate::item_deletion::DeleteFacts, ServiceError> {
        let mut facts = crate::item_deletion::DeleteFacts {
            list_page,
            ..crate::item_deletion::DeleteFacts::default()
        };
        // The protected folders ([`crate::item_deletion::ProtectedPaths`]):
        // only a row whose path is a directory can be one, so they are read
        // only for a page holding one.
        if items
            .iter()
            .any(|item| item.path.is_some() && crate::item_data::path_is_directory(item))
        {
            facts.protected = self.protected_paths().await?;
        }
        facts.active_recordings = self.active_recordings(items).await?;
        let Some(user) = user else {
            return Ok(facts);
        };
        facts.user_id = Some(parse_user_id(&user.id)?);
        facts.permissions = permissions;
        let playlists: Vec<String> = items
            .iter()
            .filter(|item| row_kind(item) == BaseItemKind::Playlist)
            .map(|item| guid_to_db(row_id(item)))
            .collect();
        if !playlists.is_empty() {
            for (playlist, owner) in self.db.playlist_owners(&playlists).await? {
                if let (Ok(playlist), Ok(owner)) =
                    (Uuid::parse_str(&playlist), Uuid::parse_str(&owner))
                {
                    facts.playlist_owners.insert(playlist, owner);
                }
            }
        }
        if facts.needs_libraries() {
            facts.libraries = self.libraries_of(items).await?;
        }
        Ok(facts)
    }

    /// `Video.IsActiveRecording` for a page: the files live captures are
    /// writing, an in-memory set read only when the page holds a video at all.
    /// Each path also as stored: a row from a reader outside the item
    /// repository keeps a recording under the data directory as
    /// `%AppDataPath%/…`.
    async fn active_recordings(
        &self,
        items: &[BaseItemEntity],
    ) -> Result<std::collections::HashSet<String>, ServiceError> {
        let Some(live_tv) = self.live_tv.get() else {
            return Ok(std::collections::HashSet::new());
        };
        if !items.iter().any(|item| kinds::is_video(row_kind(item))) {
            return Ok(std::collections::HashSet::new());
        }
        Ok(live_tv
            .active_recording_paths()
            .await?
            .into_iter()
            .flat_map(|path| [self.virtual_paths.reverse(&path), path])
            .collect())
    }

    /// `LibraryManager.GetCollectionFolders(item)` (`LibraryManager.cs:
    /// 2840-2881`) for every item: the libraries (`CollectionFolder` ids) it
    /// belongs to, which the "Allow media deletion from" grants name.
    ///
    /// Upstream walks `GetParent()` (`GetOwner()` when there is no parent) up
    /// to the folder under the `AggregateFolder` and matches that folder's
    /// path against each collection folder's `Path` and
    /// `PhysicalLocationsList`. That is the shape of a database Jellyfin
    /// scanned. In one Ferrofin scanned, a library's `CollectionFolder` owns
    /// its items directly, so a walk that reaches one stops there and
    /// answers it.
    ///
    /// One narrow row read per level of the walk for the whole set, and the
    /// collection folders once.
    async fn libraries_of(
        &self,
        items: &[BaseItemEntity],
    ) -> Result<HashMap<Uuid, Vec<Uuid>>, ServiceError> {
        let mut rows: HashMap<Uuid, LibraryHop> = items
            .iter()
            .map(|item| (row_id(item), LibraryHop::from_entity(item)))
            .collect();
        // Per item, the row its walk stands on; `None` once it has ended.
        let mut at: HashMap<Uuid, Option<Uuid>> = rows.keys().map(|id| (*id, Some(*id))).collect();
        let mut out: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        let mut tops: HashMap<Uuid, Uuid> = HashMap::new();
        for _ in 0..MAX_IMAGE_PARENT_DEPTH {
            self.read_library_hops(&at, &mut rows).await?;
            let mut moving = false;
            for (item, current) in &mut at {
                let Some(id) = *current else { continue };
                let Some(hop) = rows.get(&id) else {
                    *current = None;
                    continue;
                };
                // Ferrofin's own tree: the library owns its items directly.
                if hop.kind == BaseItemKind::CollectionFolder {
                    out.insert(*item, vec![id]);
                    *current = None;
                } else if let Some(next) = hop.next(&rows) {
                    *current = Some(next);
                    moving = true;
                } else {
                    tops.insert(*item, id);
                    *current = None;
                }
            }
            if !moving {
                break;
            }
        }
        // A walk still under way hit the cap (a `ParentId`/`OwnerId` cycle, or
        // a tree deeper than any real one): no library is known for that item,
        // so a per-library grant cannot allow deleting it. Said, not silent —
        // the same warning the inherited-image walk gives.
        for (item, current) in &at {
            if current.is_some() {
                tracing::warn!(
                    item_id = %item,
                    depth = MAX_IMAGE_PARENT_DEPTH,
                    "library walk hit its depth cap; a per-library deletion grant cannot apply"
                );
            }
        }
        if tops.is_empty() {
            return Ok(out);
        }
        let folders = self.collection_folder_locations().await?;
        for (item, top) in tops {
            let Some(path) = rows.get(&top).and_then(|hop| hop.path.as_deref()) else {
                continue;
            };
            let matched: Vec<Uuid> = folders
                .iter()
                .filter(|f| f.matches(path))
                .map(|f| f.id)
                .collect();
            if !matched.is_empty() {
                out.insert(item, matched);
            }
        }
        Ok(out)
    }

    /// Reads, in one query, every row a [`Self::libraries_of`] walk steps
    /// onto next that is not in `rows` yet.
    async fn read_library_hops(
        &self,
        at: &HashMap<Uuid, Option<Uuid>>,
        rows: &mut HashMap<Uuid, LibraryHop>,
    ) -> Result<(), ServiceError> {
        let wanted: Vec<String> = at
            .values()
            .flatten()
            .filter_map(|id| rows.get(id))
            .flat_map(|hop| [hop.parent, hop.owner])
            .flatten()
            .filter(|id| !rows.contains_key(id))
            .map(guid_to_db)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        for fetched in self.db.image_parent_rows(&wanted).await? {
            if let Ok(id) = Uuid::parse_str(&fetched.id) {
                rows.insert(id, LibraryHop::from_row(fetched));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// `BaseItem.LocationType` reads the PATH, not `IsVirtualItem`.
    ///
    /// Keying it on `IsVirtualItem` said `FileSystem` for every pathless row —
    /// including the default-constructed `Genre` upstream answers a slug miss
    /// with, where a live 10.11.8 returns `"LocationType": "Virtual"`.
    #[test]
    fn location_type_follows_the_path_the_way_base_item_does() {
        use super::location_type_of;
        use ferrofin_model::entities::LocationType;
        assert_eq!(location_type_of(None), LocationType::Virtual);
        assert_eq!(location_type_of(Some("")), LocationType::Virtual);
        assert_eq!(
            location_type_of(Some("/media/movies/A.mkv")),
            LocationType::FileSystem
        );
        assert_eq!(
            location_type_of(Some("file:///media/movies/A.mkv")),
            LocationType::FileSystem,
            "`file://` is still a file (ManagedFileSystem.IsPathFile)"
        );
        assert_eq!(
            location_type_of(Some("http://tuner.local/stream.ts")),
            LocationType::Remote
        );
    }

    use super::*;

    use crate::test_support::FakeImages;
    use chrono::{TimeZone as _, Utc};
    use ferrofin_db::entities::base_items::PeopleEntity;
    use ferrofin_db::entities::playback::TrickplayInfoEntity;
    use ferrofin_model::dto::{MediaSourceInfo, UserItemDataDto};
    use ferrofin_model::entities_media::{ChapterInfo, MediaAttachment, MediaStream};
    use ferrofin_traits::dto::DtoService as _;

    use crate::test_support::{
        fetch_item, fetch_item_opt, image_info, link_alternate_version, save_item, seed_child_item,
        seed_folder_item, seed_folder_with_data, seed_images, seed_item_of_series,
        seed_item_with_data, seed_named_item, seed_provider_id, seed_series_with_studios,
        seed_user, test_db,
    };

    // ---- Fakes for the injected siblings -------------------------------------
    //
    // Each fake returns the empty/neutral value for every method the DTO paths
    // don't exercise, and a deterministic value for the few that matter.

    /// A [`LibraryManager`] fake: `get_people` returns a fixed list,
    /// `get_item_list` serves `named_items` by name (what the by-name lookup
    /// `get_named_item(s)` is built on), everything else is empty/neutral.
    #[derive(Default)]
    struct FakeLibrary {
        people: Vec<PeopleEntity>,
        named_items: Vec<BaseItemEntity>,
    }

    /// The by-name `Person` item of each name, as the scan materializes one
    /// for every credit it saves (`update_people`), for `named_items`.
    async fn person_rows(db: &Database, names: &[&str]) -> Vec<BaseItemEntity> {
        let mut rows = Vec::new();
        for name in names {
            let id = Uuid::new_v4();
            seed_named_item(db, id, BaseItemKind::Person, name).await;
            rows.push(fetch_item(db, id).await);
        }
        rows
    }

    #[async_trait]
    impl LibraryManager for FakeLibrary {
        async fn get_item_by_id(&self, _id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
            Ok(None)
        }
        /// A named item tagged `Hidden` fails the parental check; one tagged
        /// `Fail` makes the check itself fail, and one tagged `FailLookup` the
        /// lookup by name.
        async fn get_parentally_allowed_item_ids(
            &self,
            ids: &[Uuid],
            _user: &UserEntity,
        ) -> Result<Vec<Uuid>, ServiceError> {
            if self
                .named_items
                .iter()
                .any(|row| row.tags.as_deref() == Some("Fail"))
            {
                return Err(ServiceError::backend("visibility unavailable"));
            }
            let hidden: Vec<Uuid> = self
                .named_items
                .iter()
                .filter(|row| row.tags.as_deref() == Some("Hidden"))
                .filter_map(|row| Uuid::parse_str(&row.id).ok())
                .collect();
            Ok(ids
                .iter()
                .copied()
                .filter(|id| !hidden.contains(id))
                .collect())
        }
        async fn get_item_images(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn query_items(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        /// Every view is browsed as itself, its query left as asked.
        async fn apply_user_view_builder(
            &self,
            _query: &mut ferrofin_traits::options::InternalItemsQuery,
            _view: &BaseItemEntity,
        ) -> Result<(Option<BaseItemKind>, bool), ServiceError> {
            Ok((Some(BaseItemKind::UserView), false))
        }
        async fn get_item_ids(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<Uuid>, ServiceError> {
            Ok(vec![])
        }
        async fn get_item_list(
            &self,
            query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            // Only the by-name lookup is served (`get_named_item` filters
            // `get_item_list` by name). Match the way the real by-name resolver
            // does for the other kinds — on the CLEAN value
            // (`LibraryManager::get_named_items` compares `get_clean_value(name)`
            // against the stored `CleanName`), so accents, punctuation, spacing
            // and case all fold. The real manager reads a `Person` by the id its
            // spelling derives instead (gl-1079); these tests pin the prefetch.
            let Some(name) = query.name.as_deref() else {
                return Ok(vec![]);
            };
            if self
                .named_items
                .iter()
                .any(|row| row.tags.as_deref() == Some("FailLookup"))
            {
                return Err(ServiceError::backend("lookup unavailable"));
            }
            let want = crate::text_util::get_clean_value(name);
            Ok(self
                .named_items
                .iter()
                .filter(|row| {
                    row.name
                        .as_deref()
                        .is_some_and(|n| crate::text_util::get_clean_value(n) == want)
                })
                .cloned()
                .collect())
        }
        async fn get_latest_item_list(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
            _collection_type: ferrofin_model::data::CollectionType,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(vec![])
        }
        async fn update_items(
            &self,
            _items: &[BaseItemEntity],
            _parent_id: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn delete_item(
            &self,
            _id: Uuid,
            _options: &ferrofin_traits::options::DeleteOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_people(
            &self,
            _query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<PeopleEntity>, ServiceError> {
            Ok(self.people.clone())
        }
        async fn get_people_names(
            &self,
            _query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<String>, ServiceError> {
            Ok(vec![])
        }
        async fn get_count(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<i32, ServiceError> {
            Ok(0)
        }
        async fn get_item_counts(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
            Ok(ferrofin_model::dto::ItemCounts::default())
        }
        async fn get_genres(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_studios(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_artists(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_music_genres(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_album_artists(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_query_filters_legacy(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
            Ok(ferrofin_model::querying::QueryFiltersLegacy::default())
        }
        async fn get_media_stream_languages(
            &self,
            _stream_type: ferrofin_model::entities::MediaStreamType,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
        }
        async fn queue_library_scan(&self) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A [`UserDataManager`] fake returning a canned favourite DTO for any item.
    #[derive(Default)]
    struct FakeUserData;

    #[async_trait]
    impl UserDataManager for FakeUserData {
        async fn get_content_permissions(
            &self,
            _user_id: Uuid,
        ) -> Result<Option<ContentPermissions>, ServiceError> {
            // Deletion granted, downloading denied — asymmetric on purpose so a
            // test can prove each side gates independently.
            Ok(Some(ContentPermissions {
                enable_content_deletion: true,
                ..ContentPermissions::default()
            }))
        }
        async fn save_user_data(
            &self,
            _user_id: Uuid,
            _item_id: Uuid,
            _user_data: &ferrofin_model::dto::UpdateUserItemDataDto,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_user_data_dto(
            &self,
            item_id: Uuid,
            _user_id: Uuid,
        ) -> Result<Option<UserItemDataDto>, ServiceError> {
            Ok(Some(UserItemDataDto {
                rating: None,
                played_percentage: None,
                unplayed_item_count: None,
                playback_position_ticks: 0,
                play_count: 0,
                is_favorite: true,
                likes: None,
                last_played_date: None,
                played: false,
                key: item_id.simple().to_string(),
                item_id,
            }))
        }
        async fn get_user_data_batch(
            &self,
            _item_ids: &[Uuid],
            _user_id: Uuid,
        ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
            Ok(std::collections::HashMap::new())
        }
        async fn update_play_state(
            &self,
            _user_id: Uuid,
            _item_id: Uuid,
            _reported_position_ticks: Option<i64>,
        ) -> Result<bool, ServiceError> {
            Ok(false)
        }
        async fn mark_played(
            &self,
            _user_id: Uuid,
            item_id: Uuid,
            _date_played: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<UserItemDataDto, ServiceError> {
            self.get_user_data_dto(item_id, _user_id)
                .await
                .map(|dto| dto.expect("fake always returns some"))
        }
        async fn mark_unplayed(
            &self,
            _user_id: Uuid,
            item_id: Uuid,
        ) -> Result<UserItemDataDto, ServiceError> {
            self.get_user_data_dto(item_id, _user_id)
                .await
                .map(|dto| dto.expect("fake always returns some"))
        }
        async fn reset_playback_stream_selections(
            &self,
            _user_id: Uuid,
            _item_id: Uuid,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    #[test]
    fn etag_matches_csharp_get_etag() {
        // `DateTime(2000,1,1, UTC).Ticks` is the .NET constant 630_822_816_000_000_000;
        // expected strings derived independently (python: MD5 of the UTF-16LE tick
        // string, bytes laid out as a .NET `Guid`, `"N"` format) — not via `get_md5`.
        let d = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(compute_etag(Some(d)), "52fe91fd23a6cb2a7569d114180b4a38");
        // A never-saved row matches C#'s `DateTime.MinValue` (0 ticks).
        assert_eq!(compute_etag(None), "543b6ca4c9f21c87d81daf7a932499c0");
    }

    #[test]
    fn percent_of_ticks_is_the_played_percentage_division() {
        // 50% of a 2 h runtime.
        assert!((percent_of_ticks(36_000_000_000, 72_000_000_000) - 50.0).abs() < 1e-9);
        // Tiny fractions stay positive and precise enough for display.
        assert!(percent_of_ticks(1, 72_000_000_000) > 0.0);
    }

    /// Byte-equal to Jellyfin 12.2's doubles for the same ticks, measured on
    /// `GET /UserItems/Resume`: upstream divides first, then scales
    /// (`pct = PlaybackPositionTicks / (double)RunTimeTicks; 100 * pct`), and
    /// the other order rounds differently in the last digits.
    #[rstest::rstest]
    #[case(13_206_045, 50_210_000, 26.301_623_182_632_945)]
    #[case(30_347_999, 50_210_000, 60.442_141_007_767_38)]
    #[case(31_000_576, 50_210_000, 61.741_836_287_592_11)]
    fn percent_of_ticks_matches_jellyfin_bit_for_bit(
        #[case] position: i64,
        #[case] runtime: i64,
        #[case] jellyfin: f64,
    ) {
        assert_eq!(
            percent_of_ticks(position, runtime).to_bits(),
            jellyfin.to_bits(),
            "{} != {jellyfin}",
            percent_of_ticks(position, runtime)
        );
    }

    /// A folder's `RecursiveItemCount` and its played numbers come from the SAME
    /// child count but through DIFFERENT gates, and Ferrofin emitted neither.
    ///
    /// `Folder.FillUserDataDtoValues` (v10.11.8
    /// MediaBrowser.Controller/Entities/Folder.cs:1798-1838) is behind
    /// `SupportsUserDataFromChildren` as a whole, then gates `RecursiveItemCount`
    /// on its FIELD alone and the played numbers on `SupportsPlayedStatus`.
    /// Measured on a real 10.11.8: a `MusicAlbum` carries `RecursiveItemCount`
    /// and no `PlayedPercentage`, because it overrides `SupportsPlayedStatus` to
    /// false while leaving `SupportsUserDataFromChildren` true. Collapsing the
    /// two gates into one is what would make that album wrong.
    #[tokio::test]
    async fn a_folder_carries_recursive_item_count_and_the_played_numbers_it_supports() {
        let db = test_db().await;
        let season_id = Uuid::new_v4();
        seed_folder_item(&db, season_id, BaseItemKind::Season, "Season 1", None).await;
        let album_id = Uuid::new_v4();
        seed_folder_item(&db, album_id, BaseItemKind::MusicAlbum, "Album 01", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let season = fetch_item(&db, season_id).await;
        let album = fetch_item(&db, album_id).await;
        let svc = service(db);
        // `DtoOptions::default()` is all-fields, which is what
        // `GET /Items/{id}` and `SuggestionsController` both project with.
        let options = DtoOptions::default();

        // FakeCounts reports 4 leaf descendants, 1 played.
        let dto = svc
            .get_base_item_dto(&season, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.recursive_item_count, Some(4));
        let ud = dto.user_data.as_ref().unwrap();
        assert_eq!(ud.unplayed_item_count, Some(3));
        // `100 - (unplayed / recursive) * 100`.
        assert!((ud.played_percentage.unwrap() - 25.0).abs() < 1e-9);
        assert!(!ud.played);

        // A MusicAlbum: counted, but never played-tracked.
        let album_dto = svc
            .get_base_item_dto(&album, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(album_dto.recursive_item_count, Some(4));
        // `dto.ChildCount = dto.RecursiveItemCount` for MusicAlbum/Season/
        // Playlist (DtoService.cs:473-480), which is NOT field-gated — a live
        // 10.11.8 answers `ChildCount: 3` for an album on a page that never
        // asked for one.
        assert_eq!(album_dto.child_count, Some(4));
        assert_eq!(
            album_dto
                .user_data
                .as_ref()
                .and_then(|ud| ud.played_percentage),
            None,
            "MusicAlbum overrides SupportsPlayedStatus to false"
        );

        // …and the field gate is real: no `RecursiveItemCount` field, no count.
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        let narrow_dto = svc
            .get_base_item_dto(&season, &narrow, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(narrow_dto.recursive_item_count, None);
        // v12 (Folder.cs:1983-1990) derives the played state from the COUNTS,
        // not from the `RecursiveItemCount` DTO field 10.11.8 keyed on — so
        // the percentage survives a page that never asked for the count.
        let narrow_ud = narrow_dto.user_data.as_ref().unwrap();
        assert!((narrow_ud.played_percentage.unwrap() - 25.0).abs() < 1e-9);
        assert!(!narrow_ud.played);
    }

    /// `Folder.FillUserDataDtoValues` (v12 Folder.cs:1983-1990):
    /// `if (totalCount > 0) { PlayedPercentage = played / total * 100;
    /// Played = played >= total; } else { Played = true; }` — a folder with
    /// no countable leaf is "played", and a fully-played one says so through
    /// the `>=` and not through a `pct >= 100.0` comparison.
    #[tokio::test]
    async fn folder_played_state_follows_the_counts_not_the_field() {
        let db = test_db().await;
        let season_id = Uuid::new_v4();
        seed_folder_item(&db, season_id, BaseItemKind::Season, "Season 1", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let season = fetch_item(&db, season_id).await;
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };

        // 4 of 4 played: 100 %, `Played = 4 >= 4`.
        let svc = service_with_counts(
            db.clone(),
            FakeCounts {
                played: 4,
                ..FakeCounts::default()
            },
        );
        let dto = svc
            .get_base_item_dto(&season, &narrow, Some(&user), None)
            .await
            .unwrap();
        let ud = dto.user_data.as_ref().unwrap();
        assert!((ud.played_percentage.unwrap() - 100.0).abs() < 1e-9);
        assert!(ud.played);
        assert_eq!(ud.unplayed_item_count, Some(0));

        // No countable leaf at all: no percentage, and `Played = true`.
        let svc = service_with_counts(
            db,
            FakeCounts {
                total: 0,
                played: 0,
                ..FakeCounts::default()
            },
        );
        let dto = svc
            .get_base_item_dto(&season, &narrow, Some(&user), None)
            .await
            .unwrap();
        let ud = dto.user_data.as_ref().unwrap();
        assert_eq!(ud.played_percentage, None);
        assert!(ud.played);
        assert_eq!(ud.unplayed_item_count, Some(0));
    }

    /// `DtoService.GetMappedPath` (`DtoService.cs:1827`) and
    /// `GetStaticMediaSources(item, true, user)`: a file-protocol `Path` and the
    /// item's media source go through `PathSubstitutions`; a remote path is
    /// left as it is.
    #[tokio::test]
    async fn path_and_media_sources_apply_path_substitutions() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let svc = service(db.clone()).with_configuration(
            crate::test_support::configuration_with_path_substitution(
                tmp.path(),
                "/media",
                "//nas/media",
            )
            .await,
        );
        let id = Uuid::new_v4();
        crate::test_support::seed_video_item(&db, id, BaseItemKind::Movie).await;
        let options = DtoOptions {
            fields: vec![ItemFields::Path, ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        let mut movie = fetch_item(&db, id).await;
        movie.path = Some("/media/movies/a.mkv".to_owned());
        movie.media_type = Some("Video".to_owned());
        let dto = svc
            .get_base_item_dto(&movie, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.path.as_deref(), Some("//nas/media/movies/a.mkv"));
        let sources = dto.media_sources.expect("sources");
        assert_eq!(sources[0].path.as_deref(), Some("//nas/media/movies/a.mkv"));

        movie.path = Some("http://origin/stream".to_owned());
        let dto = svc
            .get_base_item_dto(&movie, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.path.as_deref(), Some("http://origin/stream"));
    }

    /// `DtoService.NormalizeMediaSourceContainers`: an item's source names one
    /// container, the file's extension (as written) when the probed list holds
    /// it, else the list's first entry; the item's own `Container` keeps the
    /// list. Every value is what a stock Jellyfin 12.4 answers for such a file.
    #[rstest::rstest]
    #[case::mp4("/m/a.mp4", "mov,mp4,m4a,3gp,3g2,mj2", "mp4")]
    #[case::upper_case("/m/a.MP4", "mov,mp4,m4a,3gp,3g2,mj2", "MP4")]
    #[case::m4v("/m/a.m4v", "mov,mp4,m4a,3gp,3g2,mj2", "mov")]
    #[case::webm("/m/a.webm", "mkv,webm", "webm")]
    #[case::webm_codecs("/m/a.mkv", "mkv,webm", "mkv")]
    #[case::mislabelled("/m/a.mp4", "mkv", "mkv")]
    #[case::ogv("/m/a.ogv", "ogg", "ogg")]
    #[case::no_extension("/m/a", "mkv,webm", "mkv")]
    #[tokio::test]
    async fn an_items_source_names_one_container(
        #[case] path: &str,
        #[case] probed: &str,
        #[case] container: &str,
    ) {
        let db = test_db().await;
        let svc = service(db.clone());
        let id = Uuid::new_v4();
        crate::test_support::seed_video_item(&db, id, BaseItemKind::Movie).await;
        let mut movie = fetch_item(&db, id).await;
        movie.path = Some(path.to_owned());
        movie.data = Some(serde_json::json!({ "Container": probed }).to_string());
        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&movie, &options, None, None)
            .await
            .unwrap();
        let sources = dto.media_sources.expect("sources");
        assert_eq!(sources[0].container.as_deref(), Some(container));
        assert_eq!(dto.container.as_deref(), Some(probed));
    }

    /// gl-848: `BaseItemMapper.Map` expands the stored `Path`
    /// (`ExpandVirtualPath`) before `GetMappedPath` substitutes it. A row a
    /// reader outside the item repository hands over with Jellyfin's token is
    /// served expanded, then substituted.
    #[tokio::test]
    async fn path_is_expanded_before_the_path_substitutions() {
        let db = test_db().await;
        let config_dir = tempfile::tempdir().expect("tmp");
        let root = tempfile::tempdir().expect("tmp");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc = service(db.clone())
            .with_configuration(
                crate::test_support::configuration_with_path_substitution(
                    config_dir.path(),
                    &metadata,
                    "//nas/metadata",
                )
                .await,
            )
            .with_virtual_paths(VirtualPathExpander::from_paths(Arc::clone(&paths)));
        let id = Uuid::new_v4();
        crate::test_support::seed_named_item(&db, id, BaseItemKind::Genre, "Action").await;
        let mut genre = fetch_item(&db, id).await;
        genre.path = Some("%MetadataPath%/Genre/Action".to_owned());
        let options = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&genre, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.path.as_deref(), Some("//nas/metadata/Genre/Action"));
    }

    /// gl-1063: a source's `Path` is the item's, which `BaseItemMapper.Map`
    /// expands (`ExpandVirtualPath`) before `GetStaticMediaSources` reads it.
    /// A row a reader outside the item repository hands over (Next Up, similar
    /// items, a version's primary) with the token is served expanded, then
    /// substituted.
    #[tokio::test]
    async fn media_source_path_is_expanded_before_the_path_substitutions() {
        let db = test_db().await;
        let config_dir = tempfile::tempdir().expect("tmp");
        let root = tempfile::tempdir().expect("tmp");
        let paths = crate::app_paths::test_paths(root.path());
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(&*paths);
        let svc = service(db.clone())
            .with_configuration(
                crate::test_support::configuration_with_path_substitution(
                    config_dir.path(),
                    &format!("{data}/livetv"),
                    "//nas/livetv",
                )
                .await,
            )
            .with_virtual_paths(VirtualPathExpander::from_paths(Arc::clone(&paths)));
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Episode, "News").await;
        let mut episode = fetch_item(&db, id).await;
        episode.path = Some("%AppDataPath%/livetv/recordings/News.ts".to_owned());
        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&episode, &options, None, None)
            .await
            .unwrap();
        let sources = dto.media_sources.expect("sources requested");
        assert_eq!(
            sources[0].path.as_deref(),
            Some("//nas/livetv/recordings/News.ts")
        );
    }

    /// `Playlist.SupportsPlayedStatus => MediaType == Video` (`Playlist.cs:73`):
    /// only a video playlist carries the folder played numbers.
    #[tokio::test]
    async fn only_a_video_playlist_carries_played_counts() {
        let db = test_db().await;
        let playlist_id = Uuid::new_v4();
        seed_folder_item(&db, playlist_id, BaseItemKind::Playlist, "Mix", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let svc = service_with_counts(
            db.clone(),
            FakeCounts {
                played: 1,
                ..FakeCounts::default()
            },
        );
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        for (media_type, counted) in [("Video", true), ("Audio", false)] {
            let mut playlist = fetch_item(&db, playlist_id).await;
            playlist.media_type = Some(media_type.to_owned());
            let dto = svc
                .get_base_item_dto(&playlist, &narrow, Some(&user), None)
                .await
                .unwrap();
            let ud = dto.user_data.as_ref().unwrap();
            assert_eq!(ud.unplayed_item_count.is_some(), counted, "{media_type}");
            assert_eq!(ud.played_percentage.is_some(), counted, "{media_type}");
        }
    }

    /// `FillUserDataDtoValues` fills the user data `GetUserDataDto` built. A
    /// folder the manager answered none for gets no stand-in keyed by its
    /// guid, and its field-gated `RecursiveItemCount` still lands.
    #[tokio::test]
    async fn a_folder_without_user_data_gets_no_stand_in() {
        let db = test_db().await;
        let season_id = Uuid::new_v4();
        seed_folder_item(&db, season_id, BaseItemKind::Season, "Season 1", None).await;
        let season = fetch_item(&db, season_id).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let svc = service_with_counts(db, FakeCounts::default());
        let options = DtoOptions {
            fields: vec![ItemFields::RecursiveItemCount],
            ..DtoOptions::default()
        };
        let mut prefetched = Prefetched {
            played_counts: [(
                season_id,
                ferrofin_traits::persistence::PlayedAndTotal {
                    played: 1,
                    total: 3,
                },
            )]
            .into_iter()
            .collect(),
            ..Prefetched::default()
        };
        let dto = svc
            .build_dto(&season, &options, Some(&user), None, &mut prefetched, false)
            .await
            .unwrap();
        assert_eq!(dto.recursive_item_count, Some(3));
        assert!(dto.user_data.is_none(), "{:?}", dto.user_data);
    }

    /// `if (dto.RecursiveItemCount > 0) dto.ChildCount = dto.RecursiveItemCount;`
    /// (v12 DtoService.cs:614-617): a zero recursive count is not a
    /// `ChildCount: 0` — the shortcut falls through to the real
    /// `GetChildCount`, which counts the folder's direct children.
    #[tokio::test]
    async fn child_count_shortcut_skips_a_zero_recursive_count() {
        let db = test_db().await;
        let season_id = Uuid::new_v4();
        seed_folder_item(&db, season_id, BaseItemKind::Season, "Season 1", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let season = fetch_item(&db, season_id).await;
        let options = DtoOptions {
            fields: vec![ItemFields::RecursiveItemCount, ItemFields::ChildCount],
            ..DtoOptions::default()
        };
        // No leaf descendants at all, but `get_child_count_batch` (4 direct
        // children in the fake) still answers.
        let svc = service_with_counts(
            db,
            FakeCounts {
                total: 0,
                played: 0,
                ..FakeCounts::default()
            },
        );
        let dto = svc
            .get_base_item_dto(&season, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.recursive_item_count, Some(0));
        assert_eq!(dto.child_count, Some(4), "the real count, not the zero");
    }

    /// `CumulativeRunTimeTicks` is the folder's own stored runtime, field-gated,
    /// and lives in `AttachUserSpecificInfo`'s `item.IsFolder` branch (v12
    /// DtoService.cs:633-636) — which `GetBaseItemDtoInternal` calls only
    /// `if (user is not null)` (:389). Not under `EnableUserData`, though.
    #[tokio::test]
    async fn a_folder_carries_its_cumulative_run_time_ticks() {
        let db = test_db().await;
        let album_id = Uuid::new_v4();
        seed_folder_item(&db, album_id, BaseItemKind::MusicAlbum, "Album 01", None).await;
        let mut album = fetch_item(&db, album_id).await;
        album.run_time_ticks = Some(60_000_000);
        let leaf_id = Uuid::new_v4();
        seed_named_item(&db, leaf_id, BaseItemKind::Movie, "A Movie").await;
        let mut leaf = fetch_item(&db, leaf_id).await;
        leaf.run_time_ticks = Some(60_000_000);
        let user = seed_user(&db, Uuid::new_v4()).await;
        let svc = service(db);

        let dto = svc
            .get_base_item_dto(&album, &DtoOptions::default(), Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.cumulative_run_time_ticks, Some(60_000_000));
        // Still there with user data switched off — the gate is the USER, not
        // `EnableUserData`.
        let no_user_data = DtoOptions {
            enable_user_data: false,
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&album, &no_user_data, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.cumulative_run_time_ticks, Some(60_000_000));
        // An anonymous caller never enters `AttachUserSpecificInfo`.
        let anon_dto = svc
            .get_base_item_dto(&album, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(anon_dto.cumulative_run_time_ticks, None);
        // A leaf is not a folder, so it carries none however long it is.
        let leaf_dto = svc
            .get_base_item_dto(&leaf, &DtoOptions::default(), Some(&user), None)
            .await
            .unwrap();
        assert_eq!(leaf_dto.cumulative_run_time_ticks, None);
        // Field-gated.
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        let narrow_dto = svc
            .get_base_item_dto(&album, &narrow, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(narrow_dto.cumulative_run_time_ticks, None);
    }

    /// `OriginalLanguage` (v12.2 DtoService.cs:1235) is sent with no field
    /// requested, on single and batch projections alike, normalised by the
    /// `BaseItem.OriginalLanguage` setter the mapper runs on read
    /// (`"English"` → `"en"`), and never inherited: an episode without its
    /// own value sends none.
    #[tokio::test]
    async fn original_language_is_emitted_without_any_field_and_normalized() {
        let db = test_db().await;
        let movie_id = Uuid::new_v4();
        seed_named_item(&db, movie_id, BaseItemKind::Movie, "A Movie").await;
        let mut movie = fetch_item(&db, movie_id).await;
        let episode_id = Uuid::new_v4();
        seed_named_item(&db, episode_id, BaseItemKind::Episode, "An Episode").await;
        let episode = fetch_item(&db, episode_id).await;
        let svc = service(db);
        let no_fields = DtoOptions {
            fields: Vec::new(),
            ..DtoOptions::default()
        };

        movie.original_language = Some("English".into());
        let dto = svc
            .get_base_item_dto(&movie, &no_fields, None, None)
            .await
            .unwrap();
        assert_eq!(dto.original_language.as_deref(), Some("en"));

        let dto = svc
            .get_base_item_dto(&episode, &no_fields, None, None)
            .await
            .unwrap();
        assert_eq!(dto.original_language, None);

        movie.original_language = Some("ja".into());
        let dtos = svc
            .get_base_item_dtos(&[movie, episode], &no_fields, None, None, false)
            .await
            .unwrap();
        assert_eq!(dtos[0].original_language.as_deref(), Some("ja"));
        assert_eq!(dtos[1].original_language, None);
    }

    /// `DateLastMediaAdded` (v12 DtoService.cs:638-641) sits in the same
    /// user-gated folder branch, and the mapper substitutes `DateTime.MinValue`
    /// for a NULL column (`BaseItemMapper.cs:200`) — so a view that never had
    /// media added carries `0001-01-01T00:00:00Z`, never an absent key.
    #[tokio::test]
    async fn a_folder_carries_date_last_media_added_min_value_when_unset() {
        let db = test_db().await;
        let view_id = Uuid::new_v4();
        seed_folder_item(&db, view_id, BaseItemKind::UserView, "Movies", None).await;
        let mut view = fetch_item(&db, view_id).await;
        let movie_id = Uuid::new_v4();
        seed_named_item(&db, movie_id, BaseItemKind::Movie, "A Movie").await;
        let movie = fetch_item(&db, movie_id).await;
        let genre_id = Uuid::new_v4();
        seed_folder_item(&db, genre_id, BaseItemKind::Genre, "Drama", None).await;
        let genre = fetch_item(&db, genre_id).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let svc = service(db);
        let options = DtoOptions::default();

        let dto = svc
            .get_base_item_dto(&view, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            dto.date_last_media_added,
            Some(ferrofin_model::json::datetime::dotnet_min())
        );
        // A stored value is copied as is.
        let stamped = Utc.with_ymd_and_hms(2024, 5, 6, 7, 8, 9).unwrap();
        view.date_last_media_added = Some(stamped);
        let dto = svc
            .get_base_item_dto(&view, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.date_last_media_added, Some(stamped));
        // Not under `EnableUserData`: the gate is the user.
        let no_user_data = DtoOptions {
            enable_user_data: false,
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&view, &no_user_data, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.date_last_media_added, Some(stamped));
        // User-gated, folder-only, and a by-name Genre row (stored as a folder,
        // a plain `BaseItem` upstream) never enters the branch.
        for (item, user) in [(&view, None), (&movie, Some(&user)), (&genre, Some(&user))] {
            let dto = svc
                .get_base_item_dto(item, &options, user, None)
                .await
                .unwrap();
            assert_eq!(dto.date_last_media_added, None, "{:?}", item.name);
        }
    }

    /// `if (options.ContainsField(IsHD) && item.IsHD) dto.IsHD = true;` (v12
    /// DtoService.cs:1555-1562) with `BaseItem.IsHD => Height >= 720`
    /// (BaseItem.cs:404): true-only, so an SD file omits the key.
    #[tokio::test]
    async fn is_hd_is_true_only_from_the_stored_height() {
        let db = test_db().await;
        let movie_id = Uuid::new_v4();
        seed_named_item(&db, movie_id, BaseItemKind::Movie, "A Movie").await;
        let mut movie = fetch_item(&db, movie_id).await;
        let svc = service(db);

        movie.height = Some(1080);
        let dto = svc
            .get_base_item_dto(&movie, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.is_hd, Some(true));
        movie.height = Some(720);
        let dto = svc
            .get_base_item_dto(&movie, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.is_hd, Some(true), "720 is the threshold, inclusive");
        movie.height = Some(576);
        let dto = svc
            .get_base_item_dto(&movie, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.is_hd, None);
        // Field-gated.
        movie.height = Some(1080);
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&movie, &narrow, None, None)
            .await
            .unwrap();
        assert_eq!(dto.is_hd, None);
    }

    /// `MediaSourceCount` (v12 DtoService.cs:1319-1343) is emitted only when
    /// the count differs from one: `linked + local + 1`, and an alternate
    /// version answers with its primary's count (Video.cs:255-280).
    ///
    /// Two alternate rows point at `movie_id` and at nothing else, so the
    /// count can only be right when it is looked up under the PRIMARY's id —
    /// for the alternate page item as much as for the movie.
    #[tokio::test]
    async fn media_source_count_is_emitted_only_for_multi_version_videos() {
        let db = test_db().await;
        let movie_id = Uuid::new_v4();
        seed_named_item(&db, movie_id, BaseItemKind::Movie, "A Movie").await;
        let single_id = Uuid::new_v4();
        seed_named_item(&db, single_id, BaseItemKind::Movie, "Single Cut").await;
        let audio_id = Uuid::new_v4();
        seed_named_item(&db, audio_id, BaseItemKind::Audio, "Track 01").await;
        let alt_ids = [Uuid::new_v4(), Uuid::new_v4()];
        for (i, alt_id) in alt_ids.iter().enumerate() {
            seed_named_item(&db, *alt_id, BaseItemKind::Video, &format!("Cut {i}")).await;
            link_alternate_version(&db, *alt_id, movie_id).await;
        }
        let movie = fetch_item(&db, movie_id).await;
        let single = fetch_item(&db, single_id).await;
        let audio = fetch_item(&db, audio_id).await;
        let alternate = fetch_item(&db, alt_ids[0]).await;
        assert!(
            alternate.primary_version_id.is_some(),
            "fixture links the alternate"
        );
        // The fake reports no alternates at all, so a count that came from
        // the `MediaSources` rows instead of the count read would be 1 → absent.
        let svc = service_with_sources(
            db.clone(),
            FakeSources {
                no_alternates: true,
                ..FakeSources::default()
            },
        );
        let count_only = DtoOptions {
            fields: vec![ItemFields::MediaSourceCount],
            ..DtoOptions::default()
        };

        let dtos = svc
            .get_base_item_dtos(
                &[movie.clone(), single.clone(), audio, alternate],
                &count_only,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            dtos[0].media_source_count,
            Some(3),
            "primary + 2 alternates"
        );
        assert_eq!(
            dtos[1].media_source_count, None,
            "a single-version video says nothing"
        );
        assert_eq!(dtos[2].media_source_count, None, "songs always have one");
        assert_eq!(
            dtos[3].media_source_count,
            Some(3),
            "the alternate reads under its primary"
        );
        // Field-gated.
        let dto = svc
            .get_base_item_dto(&movie, &DtoOptions::with_all_fields(false), None, None)
            .await
            .unwrap();
        assert_eq!(dto.media_source_count, None);

        // With `MediaSources` requested too, the count comes from the rows the
        // sources block already read — `FakeSources` hands every primary one
        // alternate, so 2 — and no count read is needed for them.
        let svc = service(db);
        let both = DtoOptions {
            fields: vec![ItemFields::MediaSourceCount, ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&movie, &both, None, None)
            .await
            .unwrap();
        assert_eq!(dto.media_source_count, Some(2));
        assert_eq!(dto.media_sources.as_ref().map(Vec::len), Some(2));
    }

    /// The per-user `MediaSourceCount` arm (`GetAllVersions().Count(v => v.Id
    /// == video.Id || v.IsVisibleStandalone(user))`, DtoService.cs:1430-1444)
    /// runs the library's standalone visibility: a version rated above the
    /// user is not counted for them, while a user-less read counts it.
    #[tokio::test]
    async fn media_source_count_for_a_user_skips_versions_they_cannot_see() {
        let db = test_db().await;
        let movie_id = Uuid::new_v4();
        seed_named_item(&db, movie_id, BaseItemKind::Movie, "A Movie").await;
        let (open, rated) = (Uuid::new_v4(), Uuid::new_v4());
        for (i, alt_id) in [open, rated].iter().enumerate() {
            seed_named_item(&db, *alt_id, BaseItemKind::Video, &format!("Cut {i}")).await;
            link_alternate_version(&db, *alt_id, movie_id).await;
        }
        let mut rated_row = fetch_item(&db, rated).await;
        rated_row.official_rating = Some("R".to_owned());
        crate::test_support::save_item(&db, &rated_row).await;
        let mut user =
            crate::test_support::seed_user_with_defaults(&db, Uuid::from_u128(0x9001)).await;
        user.max_parental_rating_score = Some(13);
        let items = crate::test_support::item_repository_over(db.clone());
        let library = crate::library_manager::FerrofinLibraryManager::new(
            items.clone(),
            Arc::new(crate::item_count_service::FerrofinItemCountService::new(
                db.clone(),
            )),
            Arc::new(
                crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone()),
            ),
            Arc::new(crate::people_repository::FerrofinPeopleRepository::new(
                db.clone(),
            )),
        )
        .with_visibility(Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            items,
            Arc::new(crate::localization_manager::LocalizationManager::new("US")),
            "/server/data".to_owned(),
        )));
        // The group as stored: the real repository's version read.
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(library),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            }),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let count_only = DtoOptions {
            fields: vec![ItemFields::MediaSourceCount],
            ..DtoOptions::default()
        };
        let movie = fetch_item(&db, movie_id).await;
        let for_user = svc
            .get_base_item_dto(&movie, &count_only, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(for_user.media_source_count, Some(2), "the R cut is hidden");
        let anyone = svc
            .get_base_item_dto(&movie, &count_only, None, None)
            .await
            .unwrap();
        assert_eq!(anyone.media_source_count, Some(3));

        // `GetBaseItemDtos`' `IsVisible` pass runs unless the caller skips it.
        let rows = [fetch_item(&db, open).await, rated_row];
        let names = async |skip: bool| {
            svc.get_base_item_dtos(&rows, &count_only, Some(&user), None, skip)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|dto| dto.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false).await, ["Cut 0"]);
        assert_eq!(names(true).await, ["Cut 0", "Cut 1"]);
    }

    /// `PartCount` (DtoService.cs:1418-1421): a stacked video counts itself
    /// and its other parts, with no `ItemFields` gate; any other video says
    /// nothing.
    #[tokio::test]
    async fn part_count_counts_a_stacked_videos_parts() {
        let db = test_db().await;
        let stacked = Uuid::new_v4();
        crate::test_support::seed_item_with_data(
            &db,
            stacked,
            BaseItemKind::Movie,
            "Heist",
            r#"{"AdditionalParts":["/m/Heist cd2.mkv","/m/Heist cd3.mkv"],"VideoType":"VideoFile"}"#,
        )
        .await;
        let lone = Uuid::new_v4();
        crate::test_support::seed_item_with_data(
            &db,
            lone,
            BaseItemKind::Movie,
            "Ronin",
            r#"{"AdditionalParts":[],"VideoType":"VideoFile"}"#,
        )
        .await;
        let svc = service(db.clone());
        let dtos = svc
            .get_base_item_dtos(
                &[fetch_item(&db, stacked).await, fetch_item(&db, lone).await],
                &DtoOptions {
                    fields: Vec::new(),
                    ..DtoOptions::default()
                },
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(dtos[0].part_count, Some(3));
        assert_eq!(dtos[1].part_count, None);
    }

    /// A video's DTO carries its own `VideoType`, `IsoType` and
    /// `Video3DFormat` (`DtoService.cs:1409-1411`) — `VideoFile` where its
    /// `Data` names none.
    #[tokio::test]
    async fn a_videos_dto_reports_its_format() {
        use ferrofin_model::entities::{IsoType, Video3DFormat, VideoType};
        let db = test_db().await;
        let mut ids = Vec::new();
        for data in [
            r#"{"VideoType":"Dvd"}"#,
            r#"{"VideoType":"Iso","IsoType":"Dvd","Video3DFormat":"MVC"}"#,
            r#"{"AdditionalParts":[]}"#,
        ] {
            let id = Uuid::new_v4();
            crate::test_support::seed_item_with_data(&db, id, BaseItemKind::Movie, "M", data).await;
            // `CanDownload` needs a file path (`IsFileProtocol`).
            let mut row = fetch_item(&db, id).await;
            row.path = Some(format!("/media/{id}"));
            ids.push(row);
        }
        let dtos = service(db.clone())
            .get_base_item_dtos(
                &ids,
                &DtoOptions {
                    fields: vec![ItemFields::CanDownload],
                    ..DtoOptions::default()
                },
                None,
                None,
                true,
            )
            .await
            .unwrap();
        // `Video.CanDownload` (`Video.cs:444-452`): a rip never downloads;
        // a disc image or a file does.
        assert_eq!(
            dtos.iter().map(|d| d.can_download).collect::<Vec<_>>(),
            [Some(false), Some(true), Some(true)]
        );
        let formats: Vec<_> = dtos
            .iter()
            .map(|d| (d.video_type, d.iso_type, d.video3d_format))
            .collect();
        assert_eq!(
            formats,
            [
                (Some(VideoType::Dvd), None, None),
                (
                    Some(VideoType::Iso),
                    Some(IsoType::Dvd),
                    Some(Video3DFormat::Mvc)
                ),
                (Some(VideoType::VideoFile), None, None),
            ]
        );
    }

    /// `dto.Container = item.Container` (`DtoService.cs:1125`): the container
    /// the probe stored (`FFProbeVideoInfo`/`AudioFileProber`), and nothing for
    /// a folder, whatever dots its name has. A video or audio file not probed
    /// yet falls back to its extension, unless it is a disc rip's folder; a
    /// photo has no container.
    #[tokio::test]
    async fn the_dto_container_is_the_probed_one_and_folders_have_none() {
        let db = test_db().await;
        let mut rows = Vec::new();
        for (kind, data, path, is_folder, media_type) in [
            (BaseItemKind::Series, "{}", "/tv/Mr. Robot", true, None),
            (
                BaseItemKind::Movie,
                r#"{"Container":"mkv"}"#,
                "/m/Film.mp4",
                false,
                Some("Video"),
            ),
            (
                BaseItemKind::Audio,
                "{}",
                "/music/Song.FLAC",
                false,
                Some("Audio"),
            ),
            (
                BaseItemKind::Photo,
                "{}",
                "/photos/Shot.jpg",
                false,
                Some("Photo"),
            ),
            (
                BaseItemKind::Audio,
                r#"{"Container":"mp3"}"#,
                "/music/Song.mp3",
                false,
                Some("Audio"),
            ),
            (
                BaseItemKind::Movie,
                r#"{"VideoType":"BluRay"}"#,
                "/m/Movie.2010",
                false,
                Some("Video"),
            ),
        ] {
            let id = Uuid::new_v4();
            crate::test_support::seed_item_with_data(&db, id, kind, "X", data).await;
            let mut row = fetch_item(&db, id).await;
            row.path = Some(path.to_owned());
            row.is_folder = is_folder;
            row.media_type = media_type.map(str::to_owned);
            rows.push(row);
        }
        let dtos = service(db.clone())
            .get_base_item_dtos(&rows, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();
        assert_eq!(
            dtos.iter()
                .map(|d| d.container.as_deref())
                .collect::<Vec<_>>(),
            [None, Some("mkv"), Some("flac"), None, Some("mp3"), None]
        );
    }

    /// `MediaSources` lists every version of a video, the queried one first
    /// and each named by what sets it apart (`Video.GetMediaSources`): from a
    /// local alternate as much as from its primary, both on one page.
    #[tokio::test]
    async fn every_version_lists_the_whole_group_its_own_source_first() {
        let db = test_db().await;
        let (primary, alternate) = (Uuid::new_v4(), Uuid::new_v4());
        seed_named_item(&db, primary, BaseItemKind::Movie, "Movie").await;
        seed_named_item(&db, alternate, BaseItemKind::Movie, "Movie").await;
        let mut row = fetch_item(&db, primary).await;
        row.path = Some("/Movies/Movie/Movie.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.data =
            Some(r#"{"LocalAlternateVersions":["/Movies/Movie/Movie - 4K.mkv"]}"#.to_owned());
        crate::test_support::save_item(&db, &row).await;
        let mut row = fetch_item(&db, alternate).await;
        row.path = Some("/Movies/Movie/Movie - 4K.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.owner_id = Some(guid_to_db(primary));
        crate::test_support::save_item(&db, &row).await;
        link_alternate_version(&db, alternate, primary).await;
        let svc = service_with_sources(
            db.clone(),
            FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            },
        );
        let sources = DtoOptions {
            fields: vec![ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        let dtos = svc
            .get_base_item_dtos(
                &[
                    fetch_item(&db, alternate).await,
                    fetch_item(&db, primary).await,
                ],
                &sources,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        let listed = |i: usize| -> Vec<(String, String)> {
            dtos[i]
                .media_sources
                .iter()
                .flatten()
                .map(|s| (s.id.clone().unwrap(), s.name.clone().unwrap()))
                .collect()
        };
        let (p, a) = (primary.simple().to_string(), alternate.simple().to_string());
        assert_eq!(
            listed(0),
            [
                (a.clone(), "4K".to_owned()),
                (p.clone(), "Movie".to_owned())
            ]
        );
        assert_eq!(listed(1), [(p, "Movie".to_owned()), (a, "4K".to_owned())]);
    }

    /// The media source ids `dto`'s serialized `Trickplay` lists, in wire
    /// order, of those in `candidates`.
    fn trickplay_keys(dto: &BaseItemDto, candidates: &[Uuid]) -> Vec<Uuid> {
        let json = serde_json::to_string(dto).unwrap();
        let start = json.find("\"Trickplay\":{").expect("a Trickplay manifest");
        let manifest = &json[start..];
        let mut found: Vec<(usize, Uuid)> = candidates
            .iter()
            .filter_map(|id| {
                manifest
                    .find(&format!("\"{}\":{{", id.simple()))
                    .map(|at| (at, *id))
            })
            .collect();
        found.sort_unstable();
        found.into_iter().map(|(_, id)| id).collect()
    }

    /// `BaseItemDto.Trickplay` lists every version that has trickplay rows,
    /// keyed by its media source id and in `GetMediaSources` order
    /// (`TrickplayManager.GetTrickplayManifest` over
    /// `item.GetMediaSources(false)`, `TrickplayManager.cs:741-758`): the
    /// queried video's own source first, 2D before 3D, a remote `.strm`
    /// version left out, from its own DTO too. Asked from the primary, from a
    /// local version, from a linked one and from the remote one, on the page
    /// path and the single-item path, with and without `MediaSources`.
    #[tokio::test]
    async fn trickplay_lists_every_local_version_in_media_source_order() {
        let db = test_db().await;
        let (primary, local, remote, linked) = (
            Uuid::from_u128(0x1235_0001),
            Uuid::from_u128(0x1235_0002),
            Uuid::from_u128(0x1235_0003),
            Uuid::from_u128(0x1235_0004),
        );
        for id in [primary, local, remote, linked] {
            seed_named_item(&db, id, BaseItemKind::Movie, "Movie").await;
        }
        let mut row = fetch_item(&db, primary).await;
        row.path = Some("/Movies/Movie/Movie.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.data = Some(
            r#"{"LocalAlternateVersions":["/Movies/Movie/Movie - 4K.mkv","/Movies/Movie/Movie - web.strm"]}"#
                .to_owned(),
        );
        crate::test_support::save_item(&db, &row).await;
        let mut row = fetch_item(&db, local).await;
        row.path = Some("/Movies/Movie/Movie - 4K.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.owner_id = Some(guid_to_db(primary));
        crate::test_support::save_item(&db, &row).await;
        let mut row = fetch_item(&db, remote).await;
        row.path = Some("/Movies/Movie/Movie - web.strm".to_owned());
        row.media_type = Some("Video".to_owned());
        row.owner_id = Some(guid_to_db(primary));
        row.data = Some(
            r#"{"IsShortcut":true,"ShortcutPath":"http://example.invalid/movie.mkv"}"#.to_owned(),
        );
        crate::test_support::save_item(&db, &row).await;
        // Merged in from another folder, and 3D, so it sorts after the 2D local
        // version although `GetAllItemsForMediaSources` lists it first.
        let mut row = fetch_item(&db, linked).await;
        row.path = Some("/Movies/Other/Other.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.data = Some(r#"{"Video3DFormat":"HalfSideBySide"}"#.to_owned());
        crate::test_support::save_item(&db, &row).await;
        for version in [local, remote, linked] {
            link_alternate_version(&db, version, primary).await;
        }
        let svc = service_with_trickplay(
            db.clone(),
            FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            },
            TrickplayRows([primary, local, remote, linked].into_iter().collect()),
        );
        let all = [primary, local, remote, linked];
        for fields in [
            vec![ItemFields::Trickplay],
            vec![ItemFields::Trickplay, ItemFields::MediaSources],
        ] {
            let options = DtoOptions {
                fields: fields.clone(),
                ..DtoOptions::default()
            };
            let page = [
                fetch_item(&db, primary).await,
                fetch_item(&db, local).await,
                fetch_item(&db, linked).await,
                fetch_item(&db, remote).await,
            ];
            let dtos = svc
                .get_base_item_dtos(&page, &options, None, None, true)
                .await
                .unwrap();
            assert_eq!(
                trickplay_keys(&dtos[0], &all),
                [primary, local, linked],
                "{fields:?}"
            );
            assert_eq!(
                trickplay_keys(&dtos[1], &all),
                [local, primary, linked],
                "{fields:?}"
            );
            assert_eq!(
                trickplay_keys(&dtos[2], &all),
                [linked, primary, local],
                "{fields:?}"
            );
            assert_eq!(
                trickplay_keys(&dtos[3], &all),
                [primary, local, linked],
                "{fields:?}"
            );
            // The single-item path builds the same manifest.
            let single = svc
                .get_base_item_dto(&page[1], &options, None, None)
                .await
                .unwrap();
            assert_eq!(trickplay_keys(&single, &all), [local, primary, linked]);
        }
    }

    /// A video whose sources have no trickplay rows still gets `"Trickplay":
    /// {}` when the field is asked for, as Jellyfin answers.
    #[tokio::test]
    async fn trickplay_without_rows_is_an_empty_manifest() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Movie").await;
        let svc = service_with_trickplay(
            db.clone(),
            FakeSources::default(),
            TrickplayRows(std::collections::HashSet::new()),
        );
        let options = DtoOptions {
            fields: vec![ItemFields::Trickplay],
            ..DtoOptions::default()
        };
        let dtos = svc
            .get_base_item_dtos(&[fetch_item(&db, id).await], &options, None, None, true)
            .await
            .unwrap();
        let json = serde_json::to_string(&dtos[0]).unwrap();
        assert!(json.contains("\"Trickplay\":{}"), "{json}");
    }

    /// A version off the page that the user is part-way through, played after
    /// the page's video, leads that video's sources
    /// (`SetAlternateVersionResumeStates`): its user data is read off the page,
    /// the stored rows only. Passes on the base too, where the whole group was
    /// read again; it guards the off-page read the version resume now makes.
    #[tokio::test]
    async fn an_off_page_version_in_progress_leads_the_sources() {
        use ferrofin_traits::library::UserDataManager as _;
        let db = test_db().await;
        let (primary, alternate) = (Uuid::new_v4(), Uuid::new_v4());
        seed_named_item(&db, primary, BaseItemKind::Movie, "Movie").await;
        seed_named_item(&db, alternate, BaseItemKind::Movie, "Movie").await;
        let mut row = fetch_item(&db, primary).await;
        row.path = Some("/Movies/Movie/Movie.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.run_time_ticks = Some(1_000);
        row.data =
            Some(r#"{"LocalAlternateVersions":["/Movies/Movie/Movie - 4K.mkv"]}"#.to_owned());
        crate::test_support::save_item(&db, &row).await;
        let mut row = fetch_item(&db, alternate).await;
        row.path = Some("/Movies/Movie/Movie - 4K.mkv".to_owned());
        row.media_type = Some("Video".to_owned());
        row.run_time_ticks = Some(1_000);
        row.owner_id = Some(guid_to_db(primary));
        crate::test_support::save_item(&db, &row).await;
        link_alternate_version(&db, alternate, primary).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let tmp = tempfile::tempdir().expect("tmp");
        let user_data = Arc::new(crate::user_data_manager::FerrofinUserDataManager::new(
            db.clone(),
            crate::test_support::configuration_with_path_substitution(
                tmp.path(),
                "/unused",
                "/unused",
            )
            .await,
        ));
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(DbBackedLibrary { db: db.clone() }),
            user_data.clone(),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            }),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let watched = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        for (id, ticks, last_played) in [
            (primary, 300, watched - chrono::Duration::days(1)),
            (alternate, 700, watched),
        ] {
            user_data
                .save_user_data(
                    user_id,
                    id,
                    &ferrofin_model::dto::UpdateUserItemDataDto {
                        playback_position_ticks: Some(ticks),
                        last_played_date: Some(last_played),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        let dtos = svc
            .get_base_item_dtos(
                &[fetch_item(&db, primary).await],
                &DtoOptions {
                    fields: vec![ItemFields::MediaSources],
                    ..DtoOptions::default()
                },
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        let ids: Vec<String> = dtos[0]
            .media_sources
            .iter()
            .flatten()
            .filter_map(|source| source.id.clone())
            .collect();
        assert_eq!(
            ids,
            [alternate.simple().to_string(), primary.simple().to_string()]
        );
        assert_eq!(
            dtos[0]
                .user_data
                .as_ref()
                .expect("user data")
                .last_played_date,
            Some(watched)
        );
    }

    /// A playlist's or box set's members are resolved with every field
    /// (`Folder.ResolveLinkedChildren` with a parameterless `DtoOptions`), so a
    /// never-written member keys its user data by its provider id, as on its
    /// own page — where the same row in a plain list without `Fields=ProviderIds`
    /// keys it by its guid (measured on Jellyfin 12.2: `"101765"` in the
    /// playlist, the guid in a library list).
    #[tokio::test]
    async fn linked_children_key_unwritten_user_data_by_provider_id() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "Movie").await;
        seed_provider_id(&db, movie, "Tmdb", "101765").await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let tmp = tempfile::tempdir().expect("tmp");
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(crate::user_data_manager::FerrofinUserDataManager::new(
                db.clone(),
                crate::test_support::configuration_with_path_substitution(
                    tmp.path(),
                    "/unused",
                    "/unused",
                )
                .await,
            )),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let rows = [fetch_item(&db, movie).await];
        let options = DtoOptions::with_all_fields(false);
        let key =
            |dtos: Vec<BaseItemDto>| dtos[0].user_data.as_ref().expect("user data").key.clone();

        let listed = svc
            .get_base_item_dtos(&rows, &options, Some(&user), None, true)
            .await
            .unwrap();
        assert_eq!(key(listed), movie.to_string());
        let members = svc
            .get_linked_children_dtos(&rows, &options, Some(&user))
            .await
            .unwrap();
        assert_eq!(key(members), "101765");
    }

    /// A movie watched to the end on another version shows watched, with that
    /// version's last-played date and no stale resume bar of its own
    /// (`resumeData?.ApplyTo(dto.UserData)`, DtoService.cs:179, 680) — on a
    /// page without `MediaSources`, as the grid and the home rows ask. Here
    /// the versions were grouped after the watch, so nothing propagated the
    /// played state to the primary's own row.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_movie_finished_on_another_version_shows_played() {
        use ferrofin_traits::library::UserDataManager as _;
        let db = test_db().await;
        let (primary, alternate) = (Uuid::new_v4(), Uuid::new_v4());
        seed_named_item(&db, primary, BaseItemKind::Movie, "Movie").await;
        seed_named_item(&db, alternate, BaseItemKind::Movie, "Movie").await;
        for (id, path) in [
            (primary, "/Movies/Movie/Movie.mkv"),
            (alternate, "/Movies/Movie/Movie - 4K.mkv"),
        ] {
            let mut row = fetch_item(&db, id).await;
            row.path = Some(path.to_owned());
            row.media_type = Some("Video".to_owned());
            row.run_time_ticks = Some(1_000);
            crate::test_support::save_item(&db, &row).await;
        }
        link_alternate_version(&db, alternate, primary).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let tmp = tempfile::tempdir().expect("tmp");
        let user_data = Arc::new(crate::user_data_manager::FerrofinUserDataManager::new(
            db.clone(),
            crate::test_support::configuration_with_path_substitution(
                tmp.path(),
                "/unused",
                "/unused",
            )
            .await,
        ));
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            user_data.clone(),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            }),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let finished = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // Part-way through the primary long ago, then the 4K copy to the end.
        user_data
            .save_user_data(
                user_id,
                primary,
                &ferrofin_model::dto::UpdateUserItemDataDto {
                    playback_position_ticks: Some(500),
                    last_played_date: Some(finished - chrono::Duration::days(30)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        user_data
            .save_user_data(
                user_id,
                alternate,
                &ferrofin_model::dto::UpdateUserItemDataDto {
                    played: Some(true),
                    last_played_date: Some(finished),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // The groups come from the page's own version read with the sources
        // or a user's `MediaSourceCount` (the grid asks for that), and from
        // a read of their own otherwise; the fold is the same each way.
        let page = [
            fetch_item(&db, primary).await,
            fetch_item(&db, alternate).await,
        ];
        for fields in [
            vec![],
            vec![ItemFields::MediaSources],
            vec![ItemFields::MediaSourceCount],
        ] {
            let options = DtoOptions {
                fields: fields.clone(),
                ..DtoOptions::default()
            };
            let dtos = svc
                .get_base_item_dtos(&page, &options, Some(&user), None, true)
                .await
                .unwrap();
            let ud = dtos[0].user_data.as_ref().expect("user data");
            assert!(ud.played, "finished on the 4K version ({fields:?})");
            assert_eq!(ud.last_played_date, Some(finished), "{fields:?}");
            assert_eq!(
                ud.playback_position_ticks, 0,
                "no stale resume bar ({fields:?})"
            );
            assert_eq!(ud.played_percentage, None, "{fields:?}");
            // The version on the page is read as itself.
            let own = dtos[1].user_data.as_ref().expect("user data");
            assert_eq!(own.item_id, alternate);
            assert!(own.played);
        }
        // The primary alone on the page: its version's user data is read off
        // the page (the stored rows only), and folds the same way.
        let alone = [fetch_item(&db, primary).await];
        for fields in [
            vec![],
            vec![ItemFields::MediaSources],
            vec![ItemFields::MediaSourceCount],
        ] {
            let options = DtoOptions {
                fields: fields.clone(),
                ..DtoOptions::default()
            };
            let dtos = svc
                .get_base_item_dtos(&alone, &options, Some(&user), None, true)
                .await
                .unwrap();
            let ud = dtos[0].user_data.as_ref().expect("user data");
            assert!(
                ud.played,
                "finished on the 4K version, off the page ({fields:?})"
            );
            assert_eq!(ud.last_played_date, Some(finished), "{fields:?}");
            assert_eq!(ud.playback_position_ticks, 0, "{fields:?}");
        }
        // No user data asked for: none folded, none sent.
        let dtos = svc
            .get_base_item_dtos(
                &page,
                &DtoOptions {
                    enable_user_data: false,
                    ..DtoOptions::default()
                },
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert!(dtos[0].user_data.is_none());
    }

    /// [`FakeUserData`], recording every id `get_user_data_batch` is asked for,
    /// `get_stored_user_data_batch`'s included: it keeps the trait's default,
    /// which asks `get_user_data_batch`.
    #[derive(Default)]
    struct RecordingUserData(std::sync::Mutex<Vec<Uuid>>);

    #[async_trait]
    impl UserDataManager for RecordingUserData {
        async fn save_user_data(
            &self,
            user_id: Uuid,
            item_id: Uuid,
            user_data: &ferrofin_model::dto::UpdateUserItemDataDto,
        ) -> Result<(), ServiceError> {
            FakeUserData
                .save_user_data(user_id, item_id, user_data)
                .await
        }
        async fn get_user_data_dto(
            &self,
            item_id: Uuid,
            user_id: Uuid,
        ) -> Result<Option<UserItemDataDto>, ServiceError> {
            FakeUserData.get_user_data_dto(item_id, user_id).await
        }
        async fn get_user_data_batch(
            &self,
            item_ids: &[Uuid],
            user_id: Uuid,
        ) -> Result<std::collections::HashMap<Uuid, UserItemDataDto>, ServiceError> {
            self.0.lock().unwrap().extend_from_slice(item_ids);
            FakeUserData.get_user_data_batch(item_ids, user_id).await
        }
        async fn update_play_state(
            &self,
            user_id: Uuid,
            item_id: Uuid,
            reported_position_ticks: Option<i64>,
        ) -> Result<bool, ServiceError> {
            FakeUserData
                .update_play_state(user_id, item_id, reported_position_ticks)
                .await
        }
        async fn mark_played(
            &self,
            user_id: Uuid,
            item_id: Uuid,
            date_played: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<UserItemDataDto, ServiceError> {
            FakeUserData
                .mark_played(user_id, item_id, date_played)
                .await
        }
        async fn mark_unplayed(
            &self,
            user_id: Uuid,
            item_id: Uuid,
        ) -> Result<UserItemDataDto, ServiceError> {
            FakeUserData.mark_unplayed(user_id, item_id).await
        }
        async fn reset_playback_stream_selections(
            &self,
            user_id: Uuid,
            item_id: Uuid,
        ) -> Result<(), ServiceError> {
            FakeUserData
                .reset_playback_stream_selections(user_id, item_id)
                .await
        }
    }

    /// `GetResumeUserDataBatch` reads the user data of the page's grouped
    /// videos and their versions only: a video standing alone has no version
    /// to resume from, so its id is not asked for again. A grouped video on the
    /// page is not asked for again either: its data is the page's own, which
    /// upstream's `GetUserDataBatch` answers from the cache the page's batch
    /// filled (`UserDataManager.cs:204-207`). Only the version off the page is.
    #[tokio::test]
    async fn the_version_resume_reads_only_grouped_videos() {
        let db = test_db().await;
        let (primary, alternate, lone) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for (id, name, path) in [
            (primary, "Movie", "/Movies/Movie/Movie.mkv"),
            (alternate, "Movie", "/Movies/Movie/Movie - 4K.mkv"),
            (lone, "Other", "/Movies/Other/Other.mkv"),
        ] {
            seed_named_item(&db, id, BaseItemKind::Movie, name).await;
            let mut row = fetch_item(&db, id).await;
            row.path = Some(path.to_owned());
            row.media_type = Some("Video".to_owned());
            crate::test_support::save_item(&db, &row).await;
        }
        link_alternate_version(&db, alternate, primary).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_data = Arc::new(RecordingUserData::default());
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            user_data.clone(),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            }),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let page = [fetch_item(&db, primary).await, fetch_item(&db, lone).await];
        // No `MediaSources`, as the grid asks, and with them: the page's media
        // rows come from the page either way.
        for fields in [vec![], vec![ItemFields::MediaSources]] {
            user_data.0.lock().unwrap().clear();
            let options = DtoOptions {
                fields: fields.clone(),
                ..DtoOptions::default()
            };
            svc.get_base_item_dtos(&page, &options, Some(&user), None, true)
                .await
                .unwrap();
            let asked = user_data.0.lock().unwrap().clone();
            assert_eq!(asked, [alternate], "{fields:?}");
        }
    }

    /// A movie on a plain list keys its user data by its guid (no provider ids
    /// are hydrated there), and its version resume reads that same row: the
    /// `GetUserDataBatch` behind `GetResumeUserDataBatch` answers the page's own
    /// item from the cache the page's batch filled (`UserDataManager.cs:
    /// 204-207`, `DtoService.cs:171-180`). So a played row under its provider
    /// key, which the page did not choose, does not mark it played through its
    /// versions.
    #[tokio::test]
    async fn a_page_video_s_version_resume_reads_the_row_the_page_chose() {
        let db = test_db().await;
        let (primary, alternate) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, path) in [
            (primary, "/Movies/Movie/Movie.mkv"),
            (alternate, "/Movies/Movie/Movie - 4K.mkv"),
        ] {
            seed_named_item(&db, id, BaseItemKind::Movie, "Movie").await;
            let mut row = fetch_item(&db, id).await;
            row.path = Some(path.to_owned());
            row.media_type = Some("Video".to_owned());
            row.run_time_ticks = Some(1_000);
            crate::test_support::save_item(&db, &row).await;
        }
        link_alternate_version(&db, alternate, primary).await;
        seed_provider_id(&db, primary, "Tmdb", "603").await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let watched = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        crate::user_data_manager::seed_keyed_user_data(
            &db,
            user_id,
            primary,
            &primary.to_string(),
            false,
            None,
        )
        .await;
        crate::user_data_manager::seed_keyed_user_data(
            &db,
            user_id,
            primary,
            "603",
            true,
            Some(watched),
        )
        .await;
        let tmp = tempfile::tempdir().expect("tmp");
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(crate::user_data_manager::FerrofinUserDataManager::new(
                db.clone(),
                crate::test_support::configuration_with_path_substitution(
                    tmp.path(),
                    "/unused",
                    "/unused",
                )
                .await,
            )),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources {
                stored_alternates: Some(db.clone()),
                ..FakeSources::default()
            }),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let page = [fetch_item(&db, primary).await];
        let dtos = svc
            .get_base_item_dtos(
                &page,
                &DtoOptions {
                    fields: vec![],
                    ..DtoOptions::default()
                },
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        let ud = dtos[0].user_data.as_ref().expect("user data");
        assert_eq!(ud.key, primary.to_string(), "the page chose the guid row");
        assert!(!ud.played, "{ud:?}");
        assert_eq!(ud.last_played_date, None, "{ud:?}");
    }

    /// v12 assigns `Chapters` outside the `item is Video` block
    /// (DtoService.cs:1358-1361), so a folder, a series or a user view carries
    /// `[]` when the field is requested — 10.11.8 omitted the key there.
    #[tokio::test]
    async fn chapters_are_an_empty_array_on_every_non_video_kind() {
        let db = test_db().await;
        let series_id = Uuid::new_v4();
        seed_folder_item(&db, series_id, BaseItemKind::Series, "Series 01", None).await;
        let view_id = Uuid::new_v4();
        seed_folder_item(&db, view_id, BaseItemKind::UserView, "Shows", None).await;
        let audio_id = Uuid::new_v4();
        seed_named_item(&db, audio_id, BaseItemKind::Audio, "Track 01").await;
        let svc = service(db.clone());
        for id in [series_id, view_id, audio_id] {
            let item = fetch_item(&db, id).await;
            let dto = svc
                .get_base_item_dto(&item, &DtoOptions::default(), None, None)
                .await
                .unwrap();
            assert_eq!(dto.chapters, Some(Vec::new()), "{:?}", item.name);
        }
        // Field-gated still.
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        let series = fetch_item(&db, series_id).await;
        let dto = svc
            .get_base_item_dto(&series, &narrow, None, None)
            .await
            .unwrap();
        assert_eq!(dto.chapters, None);
    }

    /// `HasLyrics` is emitted on every `Audio` DTO, `false` included.
    ///
    /// `dto.HasLyrics = audio.GetMediaStreams().Any(s => s.Type ==
    /// MediaStreamType.Lyric)` (v10.11.8 DtoService.cs:308-311) — unconditional,
    /// outside the `ItemFields` system, and a plain `bool`. Ferrofin omitted the
    /// key, which is the null-where-Jellyfin-sends-non-null shape strict clients
    /// crash on.
    #[tokio::test]
    async fn an_audio_dto_always_carries_has_lyrics() {
        let db = test_db().await;
        let audio_id = Uuid::new_v4();
        seed_named_item(&db, audio_id, BaseItemKind::Audio, "Track 01").await;
        let movie_id = Uuid::new_v4();
        seed_named_item(&db, movie_id, BaseItemKind::Movie, "A Movie").await;
        let audio = fetch_item(&db, audio_id).await;
        let movie = fetch_item(&db, movie_id).await;
        let svc = service(db);

        // The fake's canned streams carry a video + a subtitle stream and no
        // lyric one, so the answer is a present `false`, not an absent key.
        let dto = svc
            .get_base_item_dto(&audio, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.has_lyrics, Some(false));
        // …and only an Audio carries it at all.
        let movie_dto = svc
            .get_base_item_dto(&movie, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(movie_dto.has_lyrics, None);
    }

    /// `SeriesStudio` is `series.Studios.FirstOrDefault()` — a value on the
    /// SERIES row, which is why an implementation that only reads the projected
    /// item's own columns emits nothing (v10.11.8
    /// Emby.Server.Implementations/Dto/DtoService.cs:1228-1234 for an episode
    /// and :1256-1262 for a season, two identical field-gated blocks).
    #[tokio::test]
    async fn an_episode_and_a_season_carry_their_series_studio() {
        let db = test_db().await;
        let series_id = Uuid::new_v4();
        seed_series_with_studios(
            &db,
            series_id,
            "Series 01",
            "Ferrofin Studios|Second Studio",
        )
        .await;
        let season_id = Uuid::new_v4();
        seed_item_of_series(&db, season_id, BaseItemKind::Season, "Season 1", series_id).await;
        let episode_id = Uuid::new_v4();
        seed_item_of_series(&db, episode_id, BaseItemKind::Episode, "S01E01", series_id).await;
        let season = fetch_item(&db, season_id).await;
        let episode = fetch_item(&db, episode_id).await;
        let svc = service(db);

        for item in [&season, &episode] {
            let dto = svc
                .get_base_item_dto(item, &DtoOptions::default(), None, None)
                .await
                .unwrap();
            assert_eq!(
                dto.series_studio.as_deref(),
                Some("Ferrofin Studios"),
                "FirstOrDefault() over the series' studio list"
            );
        }

        // Field-gated: no `SeriesStudio` field, no value — and no query for one.
        let narrow = DtoOptions {
            fields: vec![ItemFields::Path],
            ..DtoOptions::default()
        };
        let narrow_dto = svc
            .get_base_item_dto(&episode, &narrow, None, None)
            .await
            .unwrap();
        assert_eq!(narrow_dto.series_studio, None);
    }

    /// `Folder.FillUserDataDtoValues` (Folder.cs:1798) runs RecursiveItemCount
    /// and UnplayedItemCount behind the SAME `SupportsUserDataFromChildren`
    /// gate but on DIFFERENT inner conditions — the field for the first, and
    /// `SupportsPlayedStatus` for the second. `MusicArtist.SupportsPlayedStatus`
    /// is false (MusicArtist.cs:47), which is why a live 10.11.8 artist body
    /// carries `RecursiveItemCount: 3` and no `UnplayedItemCount` at all.
    #[tokio::test]
    async fn folder_dto_carries_recursive_item_count_independently_of_played_status() {
        let db = test_db().await;
        let season_id = Uuid::new_v4();
        seed_folder_item(&db, season_id, BaseItemKind::Season, "Season 1", None).await;
        let artist_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            artist_id,
            BaseItemKind::MusicArtist,
            "OnDisk",
            Some(season_id),
        )
        .await;
        let byname_id = Uuid::new_v4();
        seed_folder_item(&db, byname_id, BaseItemKind::MusicArtist, "ByName", None).await;
        let leaf_id = Uuid::new_v4();
        seed_named_item(&db, leaf_id, BaseItemKind::Movie, "A Movie").await;

        let user = seed_user(&db, Uuid::new_v4()).await;
        let season = fetch_item(&db, season_id).await;
        let artist = fetch_item(&db, artist_id).await;
        let byname = fetch_item(&db, byname_id).await;
        let leaf = fetch_item(&db, leaf_id).await;
        let svc = service(db);
        let options = DtoOptions::default();

        // FakeCounts reports 1 played of 4 leaf descendants.
        let season_dto = svc
            .get_base_item_dto(&season, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(season_dto.recursive_item_count, Some(4));
        let ud = season_dto.user_data.as_ref().unwrap();
        assert_eq!(ud.unplayed_item_count, Some(3));
        // Folder.cs:1828 — 100 - (3/4 × 100).
        assert!((ud.played_percentage.unwrap() - 25.0).abs() < 1e-9);
        assert!(!ud.played);

        // The artist shape: the count, and NO unplayed count.
        let artist_dto = svc
            .get_base_item_dto(&artist, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(artist_dto.recursive_item_count, Some(4));
        assert_eq!(
            artist_dto.user_data.as_ref().unwrap().unplayed_item_count,
            None
        );

        // An accessed-by-name artist is not a runtime folder, and a leaf never
        // is — `SupportsUserDataFromChildren` returns early for both.
        for item in [&byname, &leaf] {
            let dto = svc
                .get_base_item_dto(item, &options, Some(&user), None)
                .await
                .unwrap();
            assert_eq!(dto.recursive_item_count, None);
        }

        // The field is opt-in: without `ItemFields::RecursiveItemCount` the
        // count is absent — but the played numbers come from the counts, not
        // the field (v12 Folder.cs:1983-1990), so they stay.
        let mut narrow = DtoOptions::default();
        narrow
            .fields
            .retain(|f| *f != ItemFields::RecursiveItemCount);
        let narrow_dto = svc
            .get_base_item_dto(&season, &narrow, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(narrow_dto.recursive_item_count, None);
        let narrow_ud = narrow_dto.user_data.as_ref().unwrap();
        assert_eq!(narrow_ud.unplayed_item_count, Some(3));
        assert!((narrow_ud.played_percentage.unwrap() - 25.0).abs() < 1e-9);
        assert!(!narrow_ud.played);

        // The batch (prefetched) path agrees with the single-item path.
        let batch = svc
            .get_base_item_dtos(
                &[season.clone(), artist.clone()],
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(batch[0].recursive_item_count, Some(4));
        assert_eq!(batch[1].recursive_item_count, Some(4));
        assert_eq!(
            batch[1].user_data.as_ref().unwrap().unplayed_item_count,
            None
        );
    }

    /// v12.2 `DtoService.cs:207-209`: a page batches the played/total counts
    /// only of the folders whose `UserData` reads them —
    /// `SupportsUserDataFromChildren && (SupportsPlayedStatus ||
    /// RecursiveItemCount)`. A music artist folder supports no played status
    /// (`MusicArtist.cs:48`), so an artists page without `RecursiveItemCount`
    /// has nothing to count: batched anyway, the plain `/Artists` list paid two
    /// closure counts over every artist (22 ms of its 47 on the gl-637 corpus)
    /// and dropped them at the fill site.
    #[tokio::test]
    async fn a_page_batches_only_the_folders_its_user_data_reads() {
        let db = test_db().await;
        let music = Uuid::new_v4();
        seed_folder_item(&db, music, BaseItemKind::Folder, "music", None).await;
        let artist_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            artist_id,
            BaseItemKind::MusicArtist,
            "OnDisk",
            Some(music),
        )
        .await;
        let season_id = Uuid::new_v4();
        seed_folder_item(&db, season_id, BaseItemKind::Season, "Season 1", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let page = [
            fetch_item(&db, artist_id).await,
            fetch_item(&db, season_id).await,
        ];
        for (fields, expected) in [
            (vec![], vec![season_id]),
            (
                vec![ItemFields::RecursiveItemCount],
                vec![artist_id, season_id],
            ),
        ] {
            let counts = FakeCounts::default();
            let asks = Arc::clone(&counts.played_batch_asks);
            let svc = service_with_counts(db.clone(), counts);
            let options = DtoOptions {
                fields: fields.clone(),
                ..DtoOptions::default()
            };
            let dtos = svc
                .get_base_item_dtos(&page, &options, Some(&user), None, true)
                .await
                .unwrap();
            assert_eq!(*asks.lock().expect("asks"), expected, "fields {fields:?}");
            let artist = &dtos[0];
            assert_eq!(
                artist.recursive_item_count,
                (!fields.is_empty()).then_some(4),
                "fields {fields:?}"
            );
            assert_eq!(
                artist
                    .user_data
                    .as_ref()
                    .and_then(|u| u.unplayed_item_count),
                None
            );
            assert_eq!(
                dtos[1].user_data.as_ref().unwrap().unplayed_item_count,
                Some(3)
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // a flat sequence of per-kind assertions
    async fn folder_user_data_carries_unplayed_item_count() {
        let db = test_db().await;
        let folder_id = Uuid::new_v4();
        seed_folder_item(&db, folder_id, BaseItemKind::Season, "Season 1", None).await;
        let leaf_id = Uuid::new_v4();
        seed_named_item(&db, leaf_id, BaseItemKind::Movie, "A Movie").await;
        // A by-name row (Genre) stored IsFolder=1 but with no ancestor closure.
        let genre_id = Uuid::new_v4();
        seed_folder_item(&db, genre_id, BaseItemKind::Genre, "Drama", None).await;
        // Two MusicArtist rows, both IsFolder=1: accessed-by-name (no parent —
        // C# `IsFolder` false) and a physical artist folder (parented — C#
        // `IsFolder` true).
        let byname_artist_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            byname_artist_id,
            BaseItemKind::MusicArtist,
            "ByName",
            None,
        )
        .await;
        let physical_artist_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            physical_artist_id,
            BaseItemKind::MusicArtist,
            "OnDisk",
            Some(folder_id),
        )
        .await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let folder = fetch_item(&db, folder_id).await;
        let leaf = fetch_item(&db, leaf_id).await;
        let genre = fetch_item(&db, genre_id).await;
        let byname_artist = fetch_item(&db, byname_artist_id).await;
        let physical_artist = fetch_item(&db, physical_artist_id).await;
        let db2 = db.clone();
        let svc = service(db);
        let options = DtoOptions::default(); // enables user data

        // FakeCounts reports 1/4 leaf descendants played → UnplayedItemCount = 3,
        // on both the single-item and the batch (prefetched) path.
        let single = svc
            .get_base_item_dto(&folder, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            single.user_data.as_ref().unwrap().unplayed_item_count,
            Some(3)
        );
        let batch = svc
            .get_base_item_dtos(
                std::slice::from_ref(&folder),
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            batch[0].user_data.as_ref().unwrap().unplayed_item_count,
            Some(3)
        );

        // A leaf (non-folder) item never carries UnplayedItemCount.
        let leaf_dto = svc
            .get_base_item_dto(&leaf, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            leaf_dto.user_data.as_ref().unwrap().unplayed_item_count,
            None
        );

        // A by-name row (Genre) is stored IsFolder=1 but has no ancestor closure,
        // so it must NOT carry UnplayedItemCount on either path — Jellyfin, where
        // by-name items are `BaseItem`+`IItemByName`, never emits it.
        let genre_single = svc
            .get_base_item_dto(&genre, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            genre_single.user_data.as_ref().unwrap().unplayed_item_count,
            None
        );
        let genre_batch = svc
            .get_base_item_dtos(
                std::slice::from_ref(&genre),
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            genre_batch[0]
                .user_data
                .as_ref()
                .unwrap()
                .unplayed_item_count,
            None
        );

        // A by-name MusicArtist (no parent) is not a folder at runtime in C#
        // (`MusicArtist.IsFolder => !IsAccessedByName`) — no count on either path.
        let byname_single = svc
            .get_base_item_dto(&byname_artist, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            byname_single
                .user_data
                .as_ref()
                .unwrap()
                .unplayed_item_count,
            None
        );
        let byname_batch = svc
            .get_base_item_dtos(
                std::slice::from_ref(&byname_artist),
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            byname_batch[0]
                .user_data
                .as_ref()
                .unwrap()
                .unplayed_item_count,
            None
        );

        // A physically-parented MusicArtist IS a folder at runtime, but
        // `MusicArtist.SupportsPlayedStatus => false` (MusicArtist.cs:48) is
        // unconditional, and `Folder.FillUserDataDtoValues` (Folder.cs:1973)
        // gates the count on it — so it carries none either. Verified against a
        // live 10.11.8 whose three physically-parented artists all come back
        // with no `UnplayedItemCount`.
        let physical_single = svc
            .get_base_item_dto(&physical_artist, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            physical_single
                .user_data
                .as_ref()
                .unwrap()
                .unplayed_item_count,
            None
        );
        let physical_batch = svc
            .get_base_item_dtos(
                std::slice::from_ref(&physical_artist),
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            physical_batch[0]
                .user_data
                .as_ref()
                .unwrap()
                .unplayed_item_count,
            None
        );

        // The library containers that override `SupportsPlayedStatus` to false
        // (CollectionFolder.cs:74, UserRootFolder.cs:39, UserView.cs:66,
        // AggregateFolder.cs:50, MusicAlbum.cs:51, PhotoAlbum.cs:14) carry no
        // count either, however many played descendants they have.
        for kind in [
            BaseItemKind::CollectionFolder,
            BaseItemKind::UserRootFolder,
            BaseItemKind::UserView,
            BaseItemKind::AggregateFolder,
            BaseItemKind::MusicAlbum,
            BaseItemKind::PhotoAlbum,
        ] {
            let id = Uuid::new_v4();
            seed_folder_item(&db2, id, kind, "Container", Some(folder_id)).await;
            let row = fetch_item(&db2, id).await;
            let dto = svc
                .get_base_item_dto(&row, &options, Some(&user), None)
                .await
                .unwrap();
            assert_eq!(
                dto.user_data.as_ref().unwrap().unplayed_item_count,
                None,
                "{kind:?}"
            );
        }
    }

    /// A box set holding only another box set reads the inner set's members.
    /// v12.2 `GetPlayedAndTotalCountBatch` has no entry for the outer set (its
    /// branches stop at the inner set's own closure, and `if (total > 0 ||
    /// played > 0)` drops the 0/0), so `Folder.FillUserDataDtoValues`
    /// (Folder.cs:2042-2060) counts it per item through
    /// `GetAllDescendantIdsBatch`, which follows the inner set's links. A set
    /// read by id always counts per item (`GetBaseItemDto` passes no batch).
    #[tokio::test]
    async fn a_box_set_of_box_sets_counts_the_inner_set_s_members() {
        use ferrofin_traits::persistence::LinkedChildrenService as _;
        let db = test_db().await;
        let [outer, inner, mixed, empty, played, unplayed, single] =
            std::array::from_fn(|_| Uuid::new_v4());
        for (id, name) in [
            (outer, "Saga"),
            (inner, "Trilogy"),
            (mixed, "Mixed"),
            (empty, "Empty"),
        ] {
            seed_folder_item(&db, id, BaseItemKind::BoxSet, name, None).await;
        }
        for (id, name) in [(played, "Part 1"), (unplayed, "Part 2"), (single, "Other")] {
            seed_named_item(&db, id, BaseItemKind::Movie, name).await;
        }
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        crate::test_support::seed_user_data(&db, user_id, played, true, None).await;
        let links = crate::FerrofinLinkedChildrenService::new(db.clone());
        for (parent, child) in [
            (outer, inner),
            (inner, played),
            (inner, unplayed),
            (mixed, single),
            (mixed, inner),
        ] {
            links.upsert_linked_child(parent, child, 0).await.unwrap();
        }
        let rows = [
            fetch_item(&db, outer).await,
            fetch_item(&db, inner).await,
            fetch_item(&db, mixed).await,
            fetch_item(&db, empty).await,
        ];
        let mut svc = service(db.clone());
        svc.item_counts = Arc::new(crate::FerrofinItemCountService::new(db));
        let options = DtoOptions {
            fields: vec![ItemFields::RecursiveItemCount],
            ..DtoOptions::default()
        };
        let counts = |dto: &BaseItemDto| {
            let ud = dto.user_data.as_ref().unwrap();
            (
                ud.played,
                ud.unplayed_item_count,
                ud.played_percentage,
                dto.recursive_item_count,
            )
        };
        let page = svc
            .get_base_item_dtos(&rows, &options, Some(&user), None, true)
            .await
            .unwrap();
        let half = (false, Some(1), Some(50.0), Some(2));
        // The mixed set has a batch entry on a page: its linked movie, as
        // upstream's batch counts it (the inner set's closure is empty).
        let one_unplayed = (false, Some(1), Some(0.0), Some(1));
        // An empty set has nothing to count either way: 0/0 reads played.
        let nothing = (true, Some(0), None, Some(0));
        let got: Vec<_> = page.iter().map(counts).collect();
        assert_eq!(got, [half, half, one_unplayed, nothing]);
        let mut by_id = Vec::new();
        for row in &rows {
            let dto = svc
                .get_base_item_dto(row, &options, Some(&user), None)
                .await
                .unwrap();
            by_id.push(counts(&dto));
        }
        // By id, the mixed set follows the inner set's links too.
        let all_three = (false, Some(2), Some(1.0 / 3.0 * 100.0), Some(3));
        assert_eq!(by_id, [half, half, all_three, nothing]);
    }

    /// A read that waits until its test lets it go.
    struct HeldRead {
        asked: std::sync::atomic::AtomicBool,
        go: tokio::sync::Semaphore,
    }

    impl HeldRead {
        /// Returns once the read has been asked for, and so is held.
        async fn asked(&self) {
            while !self.asked.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        }
    }

    /// How many folders are being counted, the most at one time, and how many
    /// were.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Counting {
        now: usize,
        most: usize,
        total: usize,
    }

    /// An [`ItemCountService`] fake returning fixed name-item counts.
    ///
    /// `linked` is how many LINKED children every parent reports
    /// (`Folder.LinkedChildren.Length`). It defaults to ZERO because that is
    /// what a real `MusicAlbum`/`Season` has — upstream's own comment on the
    /// `> 0` test is "the default is an empty array, so we can't reliably use
    /// the count when it's empty" — and a fake that reported entries for every
    /// folder would hide the guard.
    ///
    /// `played`/`total` are the leaf-descendant counts every folder reports
    /// (1 of 4 by default — one played, three unplayed).
    struct FakeCounts {
        linked: i32,
        played: i32,
        total: i32,
        /// Every parent id the child-count batch was asked for, in order.
        child_count_asks: Arc<std::sync::Mutex<Vec<Uuid>>>,
        /// Every folder id the played/total batch was asked for, in order.
        played_batch_asks: Arc<std::sync::Mutex<Vec<Uuid>>>,
        /// When set, the extra counts wait to be let go.
        hold_extras: Option<Arc<HeldRead>>,
        /// The folders counted one by one.
        counting: Arc<std::sync::Mutex<Counting>>,
    }

    impl Default for FakeCounts {
        fn default() -> Self {
            Self {
                linked: 0,
                played: 1,
                total: 4,
                child_count_asks: Arc::default(),
                played_batch_asks: Arc::default(),
                hold_extras: None,
                counting: Arc::default(),
            }
        }
    }

    #[async_trait]
    impl ItemCountService for FakeCounts {
        async fn get_extra_counts_batch(
            &self,
            _owner_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, ExtraCounts>, ServiceError> {
            if let Some(hold) = &self.hold_extras {
                hold.asked.store(true, std::sync::atomic::Ordering::SeqCst);
                hold.go.acquire().await.expect("open").forget();
            }
            Ok(HashMap::new())
        }

        async fn get_count(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<i32, ServiceError> {
            Ok(0)
        }
        async fn get_item_counts(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
            Ok(ferrofin_model::dto::ItemCounts::default())
        }
        async fn get_item_counts_for_name_item(
            &self,
            _kind: BaseItemKind,
            _id: Uuid,
            _related_item_kinds: &[BaseItemKind],
            _access_filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
            Ok(ferrofin_model::dto::ItemCounts {
                movie_count: 3,
                series_count: 2,
                ..ferrofin_model::dto::ItemCounts::default()
            })
        }
        async fn get_played_and_total_count(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
            _ancestor_id: Uuid,
        ) -> Result<ferrofin_traits::persistence::PlayedAndTotal, ServiceError> {
            {
                let mut counting = self.counting.lock().expect("counting");
                counting.now += 1;
                counting.most = counting.most.max(counting.now);
                counting.total += 1;
            }
            tokio::task::yield_now().await;
            self.counting.lock().expect("counting").now -= 1;
            Ok(ferrofin_traits::persistence::PlayedAndTotal {
                played: self.played,
                total: self.total,
            })
        }
        async fn get_played_and_total_count_from_linked_children(
            &self,
            filter: &ferrofin_traits::options::InternalItemsQuery,
            parent_id: Uuid,
        ) -> Result<ferrofin_traits::persistence::PlayedAndTotal, ServiceError> {
            self.get_played_and_total_count(filter, parent_id).await
        }
        async fn get_played_and_total_count_batch(
            &self,
            folder_ids: &[Uuid],
            _user: &UserEntity,
        ) -> Result<HashMap<Uuid, ferrofin_traits::persistence::PlayedAndTotal>, ServiceError>
        {
            self.played_batch_asks
                .lock()
                .expect("asks")
                .extend_from_slice(folder_ids);
            // Every folder reports the same counts (1 of 4 leaf descendants
            // played → 3 unplayed, by default); 0/0 is left out, as the real
            // service leaves it.
            if self.played == 0 && self.total == 0 {
                return Ok(HashMap::new());
            }
            Ok(folder_ids
                .iter()
                .map(|&f| {
                    (
                        f,
                        ferrofin_traits::persistence::PlayedAndTotal {
                            played: self.played,
                            total: self.total,
                        },
                    )
                })
                .collect())
        }
        async fn get_linked_children_count_batch(
            &self,
            parent_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, i32>, ServiceError> {
            // A parent with no linked children is ABSENT from the map, exactly
            // as the real service leaves it.
            if self.linked == 0 {
                return Ok(HashMap::new());
            }
            Ok(parent_ids.iter().map(|&p| (p, self.linked)).collect())
        }
        async fn get_child_count_batch(
            &self,
            parent_ids: &[Uuid],
            _user_id: Option<Uuid>,
        ) -> Result<HashMap<Uuid, i32>, ServiceError> {
            // Every requested parent reports a fixed 4 children.
            self.child_count_asks
                .lock()
                .expect("asks lock")
                .extend_from_slice(parent_ids);
            Ok(parent_ids.iter().map(|&p| (p, 4)).collect())
        }
    }

    /// A [`MediaSourceManager`] fake — canned streams and one alternate version.
    ///
    /// `get_item_ids_with_subtitles` deliberately reports EVERY id as subtitled
    /// while the stream batch is per-id: a projection that answered
    /// `HasSubtitles` from that query instead of from the streams it already
    /// read would mark `without_subtitles` items subtitled, and the tests below
    /// would catch it.
    #[derive(Default)]
    struct FakeSources {
        /// Ids whose canned stream list carries no subtitle stream.
        without_subtitles: std::collections::HashSet<Uuid>,
        /// Ids whose canned stream list carries a lyric stream. The ids-only
        /// `get_item_ids_with_lyrics` filters on this set, like the real
        /// repository, so the lean (nothing-prefetched) path can be asserted
        /// in BOTH directions instead of only the positive one.
        with_lyrics: std::collections::HashSet<Uuid>,
        /// When set, no primary has an alternate version — the single-version
        /// shape `MediaSourceCount` stays silent on.
        no_alternates: bool,
        /// When set, the alternate versions are the rows stored here (the
        /// real repository's read), not the canned one.
        stored_alternates: Option<Database>,
        /// When set, every item's streams are these instead of the canned ones.
        streams: Option<Vec<MediaStream>>,
    }

    #[async_trait]
    impl MediaSourceManager for FakeSources {
        async fn get_item_ids_with_subtitles(
            &self,
            item_ids: &[Uuid],
        ) -> Result<Vec<Uuid>, ServiceError> {
            // Every video in these fixtures "has subtitles", so the DTO's
            // HasSubtitles emit path is exercised.
            Ok(item_ids.to_vec())
        }
        async fn get_item_ids_with_lyrics(
            &self,
            item_ids: &[Uuid],
        ) -> Result<Vec<Uuid>, ServiceError> {
            Ok(item_ids
                .iter()
                .copied()
                .filter(|id| self.with_lyrics.contains(id))
                .collect())
        }
        async fn get_media_streams(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<MediaStream>, ServiceError> {
            Ok(vec![])
        }
        async fn get_media_streams_batch(
            &self,
            item_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, Vec<MediaStream>>, ServiceError> {
            // Non-empty so the prefetched `media_streams` map is actually
            // populated in these tests: it is read by the MediaSources block
            // (the item's own source, then once per merged alternate keyed by
            // the alternate's id) and by the MediaStreams field when the DTO
            // has no sources, which is why each site may move only what no
            // later read needs. An empty map would hide a regression there.
            if let Some(streams) = &self.streams {
                return Ok(item_ids.iter().map(|id| (*id, streams.clone())).collect());
            }
            Ok(item_ids
                .iter()
                .map(|id| {
                    let mut streams = vec![MediaStream {
                        index: 0,
                        stream_type: ferrofin_model::entities::MediaStreamType::Video,
                        codec: Some("h264".to_owned()),
                        ..MediaStream::default()
                    }];
                    if !self.without_subtitles.contains(id) {
                        streams.push(MediaStream {
                            index: 1,
                            stream_type: ferrofin_model::entities::MediaStreamType::Subtitle,
                            codec: Some("subrip".to_owned()),
                            ..MediaStream::default()
                        });
                    }
                    if self.with_lyrics.contains(id) {
                        streams.push(MediaStream {
                            index: 2,
                            stream_type: ferrofin_model::entities::MediaStreamType::Lyric,
                            codec: Some("lrc".to_owned()),
                            ..MediaStream::default()
                        });
                    }
                    (*id, streams)
                })
                .collect())
        }
        async fn get_media_attachments(
            &self,
            item_id: Uuid,
        ) -> Result<Vec<MediaAttachment>, ServiceError> {
            // One canned font per item, tagged with the item it belongs to, so a
            // projection that handed a primary's attachments to its alternate (or
            // vice versa) would be caught.
            Ok(vec![MediaAttachment {
                index: 3,
                codec: Some("ttf".to_owned()),
                file_name: Some(format!("{}.ttf", item_id.simple())),
                ..MediaAttachment::default()
            }])
        }
        async fn get_playback_media_sources(
            &self,
            _item_id: Uuid,
            _user_id: Uuid,
            _allow_media_probe: bool,
            _enable_path_substitution: bool,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn get_static_media_sources(
            &self,
            _item_id: Uuid,
            _enable_path_substitution: bool,
            _user_id: Option<Uuid>,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn get_alternate_versions_batch(
            &self,
            primary_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, Vec<BaseItemEntity>>, ServiceError> {
            if let Some(db) = &self.stored_alternates {
                use crate::video_versions::VersionRowReader as _;
                return crate::video_versions::DbVersionReader(db)
                    .rows_by_primary(primary_ids)
                    .await;
            }
            // Every requested primary reports one canned alternate version.
            if self.no_alternates {
                return Ok(HashMap::new());
            }
            Ok(primary_ids
                .iter()
                .map(|&id| {
                    (
                        id,
                        vec![BaseItemEntity {
                            id: Uuid::from_u128(0xA17).to_string(),
                            name: Some("Alt Cut".to_owned()),
                            path: Some("/media/alt.mkv".to_owned()),
                            media_type: Some("Video".to_owned()),
                            primary_version_id: Some(id.to_string()),
                            ..Default::default()
                        }],
                    )
                })
                .collect())
        }
        async fn open_live_stream(
            &self,
            _request: &ferrofin_model::media_info::LiveStreamRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            Err(ServiceError::NotFound("open_live_stream".into()))
        }
        async fn get_live_stream(&self, _id: &str) -> Result<MediaSourceInfo, ServiceError> {
            Err(ServiceError::NotFound("get_live_stream".into()))
        }
        async fn close_live_stream(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A [`ChapterManager`] fake — no chapters.
    #[derive(Default)]
    struct FakeChapters;

    #[async_trait]
    impl ChapterManager for FakeChapters {
        async fn supports(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            Ok(false)
        }
        async fn save_chapters(
            &self,
            _item_id: Uuid,
            _chapters: &[ChapterInfo],
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_chapter(
            &self,
            _item_id: Uuid,
            _index: i32,
        ) -> Result<Option<ChapterInfo>, ServiceError> {
            Ok(None)
        }
        async fn get_chapters(&self, _item_id: Uuid) -> Result<Vec<ChapterInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A [`ChapterManager`] fake that records the id sets it is asked for, so a
    /// test can assert which of a page's items the prefetch decided could own
    /// chapters at all. A fake that only returned rows could not see the
    /// difference between "asked and got nothing" and "never asked".
    #[derive(Default)]
    struct RecordingChapters {
        batches: std::sync::Mutex<Vec<Vec<Uuid>>>,
        /// When set, the read fails, once that other read is held.
        fails_after: Option<Arc<HeldRead>>,
    }

    #[async_trait]
    impl ChapterManager for RecordingChapters {
        async fn supports(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn save_chapters(
            &self,
            _item_id: Uuid,
            _chapters: &[ChapterInfo],
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_chapter(
            &self,
            _item_id: Uuid,
            _index: i32,
        ) -> Result<Option<ChapterInfo>, ServiceError> {
            Ok(None)
        }
        async fn get_chapters(&self, _item_id: Uuid) -> Result<Vec<ChapterInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn get_chapters_batch(
            &self,
            item_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, Vec<ChapterInfo>>, ServiceError> {
            if let Ok(mut batches) = self.batches.lock() {
                batches.push(item_ids.to_vec());
            }
            if let Some(held) = &self.fails_after {
                held.asked().await;
                return Err(ServiceError::backend("chapters unavailable"));
            }
            Ok(HashMap::new())
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A [`ChapterManager`] fake with one thumbnailed and one bare chapter.
    struct ChaptersWithImages;

    #[async_trait]
    impl ChapterManager for ChaptersWithImages {
        async fn supports(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn save_chapters(
            &self,
            _item_id: Uuid,
            _chapters: &[ChapterInfo],
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_chapter(
            &self,
            _item_id: Uuid,
            _index: i32,
        ) -> Result<Option<ChapterInfo>, ServiceError> {
            Ok(None)
        }
        async fn get_chapters(&self, _item_id: Uuid) -> Result<Vec<ChapterInfo>, ServiceError> {
            Ok(vec![
                ChapterInfo {
                    start_position_ticks: 0,
                    name: Some("Opening".to_owned()),
                    image_path: Some("/meta/chapters/0.jpg".to_owned()),
                    // An extracted image carries its file's date.
                    image_date_modified: chrono::DateTime::UNIX_EPOCH,
                    ..ChapterInfo::default()
                },
                ChapterInfo {
                    start_position_ticks: 100_000_000,
                    name: Some("No thumbnail".to_owned()),
                    ..ChapterInfo::default()
                },
            ])
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A [`TrickplayManager`] fake — one canned 320-wide row per item.
    #[derive(Default)]
    struct FakeTrickplay;

    #[async_trait]
    impl TrickplayManager for FakeTrickplay {
        async fn refresh_trickplay_data(
            &self,
            _item_id: Uuid,
            _replace: bool,
            _library_options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_trickplay_resolutions(
            &self,
            item_id: Uuid,
        ) -> Result<HashMap<i32, TrickplayInfoEntity>, ServiceError> {
            // Non-empty, so a page that drops an item's manifest shows.
            Ok(HashMap::from([(
                320,
                TrickplayInfoEntity {
                    item_id: item_id.to_string(),
                    width: 320,
                    height: 180,
                    tile_width: 10,
                    tile_height: 10,
                    thumbnail_count: 100,
                    interval: 10000,
                    bandwidth: 1000,
                },
            )]))
        }
        async fn get_trickplay_items(
            &self,
            _limit: i32,
            _offset: i32,
        ) -> Result<Vec<TrickplayInfoEntity>, ServiceError> {
            Ok(vec![])
        }
        async fn save_trickplay_info(
            &self,
            _info: &TrickplayInfoEntity,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn delete_trickplay_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_hls_playlist(
            &self,
            _item_id: Uuid,
            _width: i32,
            _api_key: Option<&str>,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn get_trickplay_tile_path(
            &self,
            _item_id: Uuid,
            _width: i32,
            _index: i32,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
    }

    /// A [`TrickplayManager`] fake whose listed items each have one stored
    /// 320-wide trickplay row, as the real manager reads them.
    struct TrickplayRows(std::collections::HashSet<Uuid>);

    impl TrickplayRows {
        fn rows(&self, item_id: Uuid) -> HashMap<i32, TrickplayInfoEntity> {
            if !self.0.contains(&item_id) {
                return HashMap::new();
            }
            HashMap::from([(
                320,
                TrickplayInfoEntity {
                    item_id: guid_to_db(item_id),
                    width: 320,
                    height: 180,
                    tile_width: 10,
                    tile_height: 10,
                    thumbnail_count: 100,
                    interval: 10000,
                    bandwidth: 1000,
                },
            )])
        }
    }

    #[async_trait]
    impl TrickplayManager for TrickplayRows {
        async fn refresh_trickplay_data(
            &self,
            _item_id: Uuid,
            _replace: bool,
            _library_options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_trickplay_resolutions(
            &self,
            item_id: Uuid,
        ) -> Result<HashMap<i32, TrickplayInfoEntity>, ServiceError> {
            Ok(self.rows(item_id))
        }
        async fn get_trickplay_items(
            &self,
            _limit: i32,
            _offset: i32,
        ) -> Result<Vec<TrickplayInfoEntity>, ServiceError> {
            Ok(vec![])
        }
        async fn save_trickplay_info(
            &self,
            _info: &TrickplayInfoEntity,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn delete_trickplay_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_hls_playlist(
            &self,
            _item_id: Uuid,
            _width: i32,
            _api_key: Option<&str>,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn get_trickplay_tile_path(
            &self,
            _item_id: Uuid,
            _width: i32,
            _index: i32,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
    }

    /// [`service_with_sources`] with a trickplay manager the caller shapes.
    fn service_with_trickplay(
        db: Database,
        sources: FakeSources,
        trickplay: TrickplayRows,
    ) -> FerrofinDtoService {
        FerrofinDtoService::new(
            db,
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(sources),
            Arc::new(FakeChapters),
            Arc::new(trickplay),
        )
    }

    /// Builds a DTO service over `db` wired to the fakes, with an optional custom
    /// library fake (for the people test).
    fn service_with(db: Database, library: Arc<dyn LibraryManager>) -> FerrofinDtoService {
        FerrofinDtoService::new(
            db,
            "server-1".into(),
            library,
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        )
    }

    /// [`service`] with a chapter manager that has thumbnailed chapters.
    fn service_with_chapters(db: Database) -> FerrofinDtoService {
        FerrofinDtoService::new(
            db,
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(ChaptersWithImages),
            Arc::new(FakeTrickplay),
        )
    }

    fn service(db: Database) -> FerrofinDtoService {
        service_with(db, Arc::new(FakeLibrary::default()))
    }

    /// [`service`] over a count service the caller shapes.
    fn service_with_counts(db: Database, counts: FakeCounts) -> FerrofinDtoService {
        FerrofinDtoService::new(
            db,
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(counts),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        )
    }

    /// [`service`] whose count service reports `linked` linked children for
    /// every parent — the `Folder.LinkedChildren.Length` half of upstream's
    /// ChildCount shortcut.
    fn service_with_linked_children(db: Database, linked: i32) -> FerrofinDtoService {
        service_with_counts(
            db,
            FakeCounts {
                linked,
                ..FakeCounts::default()
            },
        )
    }

    /// [`service`] with a media-source fake whose canned streams the caller
    /// controls.
    fn service_with_sources(db: Database, sources: FakeSources) -> FerrofinDtoService {
        FerrofinDtoService::new(
            db,
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(sources),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        )
    }

    #[tokio::test]
    async fn extra_counts_enable_client_controls_and_honor_field_selection() {
        let db = test_db().await;
        let owner = Uuid::new_v4();
        let empty = Uuid::new_v4();
        seed_named_item(&db, owner, BaseItemKind::Movie, "With extras").await;
        seed_named_item(&db, empty, BaseItemKind::Movie, "Without extras").await;
        // Every known extra type, plus owned non-extras and an invalid type.
        // Unknown (0) is a special feature; theme media (8/9) are not.
        for extra_type in (0..=12).map(Some).chain([None]) {
            let id = Uuid::new_v4();
            seed_named_item(&db, id, BaseItemKind::Video, "Extra").await;
            let mut row = fetch_item(&db, id).await;
            row.owner_id = Some(guid_to_db(owner));
            row.extra_type = extra_type;
            save_item(&db, &row).await;
        }
        let movie = fetch_item(&db, owner).await;
        let empty_movie = fetch_item(&db, empty).await;
        let mut svc = service(db.clone());
        svc.item_counts = Arc::new(crate::FerrofinItemCountService::new(db));
        let both = DtoOptions {
            fields: vec![
                ItemFields::SpecialFeatureCount,
                ItemFields::LocalTrailerCount,
            ],
            ..DtoOptions::default()
        };
        let dtos = svc
            .get_base_item_dtos(
                &[movie.clone(), empty_movie, movie.clone()],
                &both,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(dtos[0].special_feature_count, Some(9));
        assert_eq!(dtos[0].local_trailer_count, Some(1));
        assert_eq!(dtos[1].special_feature_count, Some(0));
        assert_eq!(dtos[1].local_trailer_count, Some(0));
        assert_eq!(
            dtos[2].special_feature_count,
            Some(9),
            "duplicate owner on a page"
        );
        assert_eq!(dtos[2].local_trailer_count, Some(1));
        for (fields, special, trailers) in [
            (vec![ItemFields::SpecialFeatureCount], Some(9), None),
            (vec![ItemFields::LocalTrailerCount], None, Some(1)),
            (vec![], None, None),
        ] {
            let dto = svc
                .get_base_item_dto(
                    &movie,
                    &DtoOptions {
                        fields,
                        ..both.clone()
                    },
                    None,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(dto.special_feature_count, special);
            assert_eq!(dto.local_trailer_count, trailers);
            let json = serde_json::to_value(dto).unwrap();
            assert_eq!(json.get("SpecialFeatureCount").is_some(), special.is_some());
            assert_eq!(json.get("LocalTrailerCount").is_some(), trailers.is_some());
        }
    }

    #[tokio::test]
    async fn extra_counts_include_linked_owners_once_for_every_version() {
        let db = test_db().await;
        let primary = Uuid::new_v4();
        let alternate = Uuid::new_v4();
        let extra = Uuid::new_v4();
        for (id, kind) in [
            (primary, BaseItemKind::Movie),
            (alternate, BaseItemKind::Movie),
            (extra, BaseItemKind::Trailer),
        ] {
            seed_named_item(&db, id, kind, "Item").await;
        }
        let mut version = fetch_item(&db, alternate).await;
        version.primary_version_id = Some(guid_to_db(primary));
        save_item(&db, &version).await;
        let mut trailer = fetch_item(&db, extra).await;
        trailer.owner_id = Some(guid_to_db(alternate));
        trailer.extra_type = Some(2);
        save_item(&db, &trailer).await;
        ferrofin_traits::persistence::LinkedChildrenService::upsert_linked_child(
            &crate::FerrofinLinkedChildrenService::new(db.clone()),
            primary,
            alternate,
            3,
        )
        .await
        .unwrap();
        let counts = Arc::new(crate::FerrofinItemCountService::new(db.clone()));
        let library = Arc::new(crate::FerrofinLibraryManager::new(
            Arc::new(crate::FerrofinItemRepository::new(
                db.clone(),
                Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
            )),
            counts.clone(),
            Arc::new(crate::FerrofinItemPersistenceService::new(db.clone())),
            Arc::new(crate::FerrofinPeopleRepository::new(db.clone())),
        ));
        let mut svc = service_with(db.clone(), library);
        svc.item_counts = counts;
        let primary_row = fetch_item(&db, primary).await;
        let dtos = svc
            .get_base_item_dtos(
                &[primary_row.clone(), version, primary_row],
                &DtoOptions {
                    fields: vec![
                        ItemFields::SpecialFeatureCount,
                        ItemFields::LocalTrailerCount,
                    ],
                    ..Default::default()
                },
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert!(
            dtos.iter()
                .all(|dto| dto.local_trailer_count == Some(1)
                    && dto.special_feature_count == Some(0))
        );
    }

    // A folder or a by-name item owns no chapter, stream, trickplay or
    // alternate-version row, so an all-fields page of them must not spend four
    // round trips proving it. Upstream never asks — a C# `Folder` has no
    // streams in memory — and `/Library/MediaFolders`, `/Persons` and
    // `/Items/{id}/Ancestors` are exactly such pages.
    #[tokio::test]
    async fn a_series_dto_carries_an_empty_air_days_array_never_null() {
        // C# v10.11.8 `DtoService.cs:1243` `dto.AirDays = series.AirDays`, and
        // v10.11.8 `Series.cs:31` initialises `AirDays = Array.Empty<DayOfWeek>()` — a
        // non-nullable array 10.11.8 never persists, so every Series DTO
        // serializes `"AirDays": []`. Ferrofin omitted the key entirely, the
        // null-where-Jellyfin-sends-non-null shape strict clients crash on.
        let db = test_db().await;
        let series = Uuid::new_v4();
        let movie = Uuid::new_v4();
        seed_named_item(&db, series, BaseItemKind::Series, "Firefly").await;
        seed_named_item(&db, movie, BaseItemKind::Movie, "Serenity").await;
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        let rows = vec![fetch_item(&db, series).await, fetch_item(&db, movie).await];
        let dtos = svc
            .get_base_item_dtos(&rows, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();
        assert_eq!(dtos[0].air_days.as_deref(), Some(&[][..]));
        // Only a Series carries it — C# guards on `item is Series tmp`.
        assert_eq!(dtos[1].air_days, None);
    }

    /// `dto.Status = series.Status?.ToString()` (v12 DtoService.cs:1483), read
    /// from the `Data` blob's `"Status"` — the only home the property has —
    /// and only on a Series: a movie whose blob carries the key stays silent.
    #[tokio::test]
    async fn a_series_dto_carries_its_status_from_the_data_blob() {
        let db = test_db().await;
        let ended = Uuid::new_v4();
        let unset = Uuid::new_v4();
        let movie = Uuid::new_v4();
        seed_item_with_data(
            &db,
            ended,
            BaseItemKind::Series,
            "Firefly",
            r#"{"AirDays":["Friday"],"AirTime":"20:00","Status":"Ended"}"#,
        )
        .await;
        seed_named_item(&db, unset, BaseItemKind::Series, "Unknown").await;
        seed_item_with_data(
            &db,
            movie,
            BaseItemKind::Movie,
            "Serenity",
            r#"{"Status":"Ended"}"#,
        )
        .await;
        let svc = service(db.clone());
        let rows = vec![
            fetch_item(&db, ended).await,
            fetch_item(&db, unset).await,
            fetch_item(&db, movie).await,
        ];
        let dtos = svc
            .get_base_item_dtos(&rows, &DtoOptions::with_all_fields(false), None, None, true)
            .await
            .unwrap();
        assert_eq!(dtos[0].status.as_deref(), Some("Ended"));
        assert_eq!(
            dtos[0].air_days.as_deref(),
            Some(&[ferrofin_model::dto::DayOfWeek::Friday][..])
        );
        assert_eq!(dtos[0].air_time.as_deref(), Some("20:00"));
        assert_eq!(dtos[1].status, None);
        assert_eq!(dtos[1].air_days.as_deref(), Some(&[][..]), "never null");
        assert_eq!(dtos[1].air_time, None);
        assert_eq!(dtos[2].status, None);
        assert_eq!(dtos[2].air_days, None, "only a Series carries them");
    }

    /// `if (item is IHasDisplayOrder hasDisplayOrder) dto.DisplayOrder = …`
    /// (`DtoService.cs:1207-1210`): a series and a collection carry it from
    /// their `Data` blob; a blank or missing value, and every other kind, do
    /// not.
    #[tokio::test]
    async fn series_and_collection_dtos_carry_their_display_order() {
        let db = test_db().await;
        let dvd = Uuid::new_v4();
        let blank = Uuid::new_v4();
        let collection = Uuid::new_v4();
        let movie = Uuid::new_v4();
        seed_item_with_data(
            &db,
            dvd,
            BaseItemKind::Series,
            "A",
            r#"{"DisplayOrder":"dvd"}"#,
        )
        .await;
        seed_item_with_data(
            &db,
            blank,
            BaseItemKind::Series,
            "B",
            r#"{"DisplayOrder":""}"#,
        )
        .await;
        seed_item_with_data(
            &db,
            collection,
            BaseItemKind::BoxSet,
            "C",
            r#"{"DisplayOrder":"PremiereDate"}"#,
        )
        .await;
        seed_item_with_data(
            &db,
            movie,
            BaseItemKind::Movie,
            "D",
            r#"{"DisplayOrder":"dvd"}"#,
        )
        .await;
        let svc = service(db.clone());
        let mut rows = Vec::new();
        for id in [dvd, blank, collection, movie] {
            rows.push(fetch_item(&db, id).await);
        }
        let dtos = svc
            .get_base_item_dtos(&rows, &DtoOptions::with_all_fields(false), None, None, true)
            .await
            .unwrap();
        let orders: Vec<_> = dtos
            .iter()
            .map(|dto| dto.display_order.as_deref())
            .collect();
        assert_eq!(orders, [Some("dvd"), None, Some("PremiereDate"), None]);
    }

    // ---- Inherited / parent images (v12 DtoService.AddInheritedImages) -------

    /// The exact test-data shape: an episode with no images, under a season
    /// with `folder.jpg`, under a series with `poster.jpg` + `fanart.jpg`.
    /// Seeds the three rows, links them, and returns (episode, season, series).
    async fn seed_episode_tree(db: &Database) -> (BaseItemEntity, Uuid, Uuid) {
        let series_id = Uuid::new_v4();
        let season_id = Uuid::new_v4();
        let episode_id = Uuid::new_v4();
        seed_folder_item(db, series_id, BaseItemKind::Series, "The Cold Ocean", None).await;
        seed_item_of_series(db, season_id, BaseItemKind::Season, "Season 1", series_id).await;
        let mut season = fetch_item(db, season_id).await;
        season.parent_id = Some(guid_to_db(series_id));
        save_item(db, &season).await;
        seed_item_of_series(
            db,
            episode_id,
            BaseItemKind::Episode,
            "Sour Secret",
            series_id,
        )
        .await;
        let mut episode = fetch_item(db, episode_id).await;
        episode.parent_id = Some(guid_to_db(season_id));
        episode.season_id = Some(guid_to_db(season_id));
        save_item(db, &episode).await;
        seed_images(
            db,
            series_id,
            &[
                image_info(
                    ImageType::Primary,
                    "/shows/poster.jpg",
                    Some("series-primary"),
                ),
                image_info(
                    ImageType::Backdrop,
                    "/shows/fanart.jpg",
                    Some("series-backdrop"),
                ),
            ],
        )
        .await;
        seed_images(
            db,
            season_id,
            &[image_info(
                ImageType::Primary,
                "/shows/Season 01/folder.jpg",
                Some("season-primary"),
            )],
        )
        .await;
        (fetch_item(db, episode_id).await, season_id, series_id)
    }

    /// gl-849: every tag hashes its OWNER's path (`GetImageCacheTag(item,
    /// image) => GetImageCacheTag(item.Path, image.DateModified)`), never the
    /// image file's: the episode's own Primary its path, the season's poster
    /// the season's, the series' poster and backdrop the series' — a stored
    /// `%MetadataPath%` expanded first.
    #[tokio::test]
    async fn image_tags_hash_the_owning_items_path() {
        let db = test_db().await;
        let (mut episode, season_id, series_id) = seed_episode_tree(&db).await;
        for (id, path) in [
            (season_id, "/shows/Season 01"),
            (series_id, "%MetadataPath%/shows"),
        ] {
            let mut row = fetch_item(&db, id).await;
            row.path = Some(path.to_owned());
            save_item(&db, &row).await;
        }
        let episode_id = row_id(&episode);
        seed_images(
            &db,
            episode_id,
            &[image_info(
                ImageType::Primary,
                "/shows/Season 01/e01.jpg",
                None,
            )],
        )
        .await;
        episode.path = Some("/shows/Season 01/e01.mkv".to_owned());
        let root = tempfile::tempdir().expect("tmp");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc =
            service(db).with_virtual_paths(VirtualPathExpander::from_paths(Arc::clone(&paths)));
        let options = DtoOptions {
            image_type_limit: 1,
            image_types: vec![ImageType::Primary, ImageType::Backdrop, ImageType::Thumb],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&episode, &options, None, None)
            .await
            .unwrap();
        assert_eq!(
            dto.image_tags
                .as_ref()
                .and_then(|tags| tags.get(&ImageType::Primary))
                .map(String::as_str),
            Some("tag:/shows/Season 01/e01.jpg@/shows/Season 01/e01.mkv")
        );
        assert_eq!(
            dto.parent_primary_image_tag.as_deref(),
            Some("tag:/shows/Season 01/folder.jpg@/shows/Season 01")
        );
        assert_eq!(
            dto.series_primary_image_tag.as_deref(),
            Some(format!("tag:/shows/poster.jpg@{metadata}/shows").as_str())
        );
        assert_eq!(
            dto.parent_backdrop_image_tags,
            Some(vec![format!("tag:/shows/fanart.jpg@{metadata}/shows")])
        );
    }

    /// The page shape jellyfin-web asks for on the Episodes list —
    /// `EnableImageTypes=Primary,Backdrop,Thumb` (a Thumb limit, so the walk
    /// runs): the episode borrows the season's poster as its parent primary,
    /// the series' poster as `SeriesPrimaryImageTag`, the series' backdrop as
    /// its parent backdrop, and the series' aspect ratio.
    #[tokio::test]
    async fn an_episode_without_images_inherits_its_season_and_series_images() {
        let db = test_db().await;
        let (episode, season_id, series_id) = seed_episode_tree(&db).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::PrimaryImageAspectRatio],
            image_type_limit: 1,
            image_types: vec![ImageType::Primary, ImageType::Backdrop, ImageType::Thumb],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&episode, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.image_tags, Some(HashMap::new()), "no images of its own");
        assert_eq!(dto.parent_primary_image_item_id, Some(season_id));
        assert_eq!(
            dto.parent_primary_image_tag.as_deref(),
            Some("tag:/shows/Season 01/folder.jpg")
        );
        assert_eq!(
            dto.series_primary_image_tag.as_deref(),
            Some("tag:/shows/poster.jpg")
        );
        assert_eq!(dto.parent_backdrop_item_id, Some(series_id));
        assert_eq!(
            dto.parent_backdrop_image_tags.as_deref(),
            Some(&["tag:/shows/fanart.jpg".to_owned()][..])
        );
        // The FakeImages dimension is 400×200.
        assert!((dto.primary_image_aspect_ratio.unwrap() - 2.0).abs() < 1e-9);
        // The blurhashes of the borrowed images ride along under their tags.
        let hashes = dto.image_blur_hashes.as_ref().unwrap();
        assert_eq!(
            hashes[&ImageType::Primary]["tag:/shows/Season 01/folder.jpg"],
            "season-primary"
        );
        assert_eq!(
            hashes[&ImageType::Primary]["tag:/shows/poster.jpg"],
            "series-primary"
        );
        assert_eq!(
            hashes[&ImageType::Backdrop]["tag:/shows/fanart.jpg"],
            "series-backdrop"
        );
        // Nothing has a Thumb or a Logo, so no parent thumb/logo either.
        assert_eq!(dto.parent_thumb_item_id, None);
        assert_eq!(dto.parent_logo_item_id, None);
    }

    /// The loop of `AddInheritedImages` starts only on a missing Logo or
    /// Thumb with a positive limit (`parent` is null on entry, `artLimit` is
    /// forced 0): with `EnableImageTypes=Primary,Backdrop` it never runs,
    /// so no `ParentBackdrop*` — while the Episode block, which is not part
    /// of the loop, still fills the series/season primaries. Ported verbatim.
    #[tokio::test]
    async fn a_primary_backdrop_only_request_never_walks_the_parents() {
        let db = test_db().await;
        let (episode, season_id, series_id) = seed_episode_tree(&db).await;
        let svc = service(db);
        let options = DtoOptions {
            image_type_limit: 1,
            image_types: vec![ImageType::Primary, ImageType::Backdrop],
            ..DtoOptions::with_all_fields(false)
        };
        let dto = svc
            .get_base_item_dto(&episode, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.parent_backdrop_item_id, None);
        assert_eq!(dto.parent_backdrop_image_tags, None);
        assert_eq!(dto.parent_primary_image_item_id, Some(season_id));
        assert_eq!(
            dto.series_primary_image_tag.as_deref(),
            Some("tag:/shows/poster.jpg")
        );
        // The series' ratio is attached even though the field was never
        // requested — the block is ungated (:1440-1443).
        assert!((dto.primary_image_aspect_ratio.unwrap() - 2.0).abs() < 1e-9);
        let _ = series_id;
    }

    /// `EnableImages=false`: every limit is 0, so `AddInheritedImages`
    /// returns at once and no parent primary is set — but the Episode block
    /// still stamps `SeriesPrimaryImageTag`, and because `dto.ImageTags` is
    /// null the series' aspect ratio lands even on an episode that has a
    /// poster of its own (the `ImageTags is null ||` quirk, :1440).
    #[tokio::test]
    async fn with_images_off_the_series_primary_tag_and_ratio_still_land() {
        let db = test_db().await;
        let (episode, _season_id, _series_id) = seed_episode_tree(&db).await;
        seed_images(
            &db,
            row_id(&episode),
            &[image_info(
                ImageType::Primary,
                "/shows/S01E01-thumb.jpg",
                None,
            )],
        )
        .await;
        let svc = service(db);
        let options = DtoOptions {
            enable_images: false,
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&episode, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.image_tags, None);
        assert_eq!(
            dto.series_primary_image_tag.as_deref(),
            Some("tag:/shows/poster.jpg")
        );
        assert_eq!(dto.parent_primary_image_item_id, None);
        assert_eq!(dto.parent_backdrop_item_id, None);
        assert!((dto.primary_image_aspect_ratio.unwrap() - 2.0).abs() < 1e-9);
    }

    /// A season borrows only the series' poster (`SeriesPrimaryImageTag` and
    /// the ratio, :1503-1516) — no `ParentPrimaryImage*` — and, through the
    /// walk, the series' backdrop.
    #[tokio::test]
    async fn a_season_inherits_the_series_poster_and_backdrop() {
        let db = test_db().await;
        let (episode, season_id, series_id) = seed_episode_tree(&db).await;
        let _ = episode;
        let season = fetch_item(&db, season_id).await;
        let svc = service(db);
        let options = DtoOptions {
            image_types: vec![ImageType::Primary, ImageType::Backdrop, ImageType::Thumb],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&season, &options, None, None)
            .await
            .unwrap();
        assert_eq!(
            dto.image_tags
                .as_ref()
                .and_then(|t| t.get(&ImageType::Primary))
                .map(String::as_str),
            Some("tag:/shows/Season 01/folder.jpg"),
            "its own poster"
        );
        assert_eq!(
            dto.series_primary_image_tag.as_deref(),
            Some("tag:/shows/poster.jpg")
        );
        assert_eq!(dto.parent_primary_image_item_id, None);
        assert_eq!(dto.parent_backdrop_item_id, Some(series_id));
        // Its own poster is there, so the season's OWN ratio stays.
        assert!((dto.primary_image_aspect_ratio.unwrap() - 2.0).abs() < 1e-9);
    }

    /// gl-1678: a series on the page is also its episodes' image parent, so
    /// its id is in the page's image read twice. On a page past one IN-list
    /// chunk the two copies fall in different chunks, and each must still
    /// read its one backdrop once, as Jellyfin lists it.
    #[tokio::test]
    async fn a_series_on_a_page_past_one_chunk_lists_its_backdrop_once() {
        let db = test_db().await;
        let (episode, _season_id, series_id) = seed_episode_tree(&db).await;
        let mut page = vec![fetch_item(&db, series_id).await, episode.clone()];
        for _ in 0..db.backend().list_max() {
            let mut other = episode.clone();
            other.id = guid_to_db(Uuid::new_v4());
            page.push(other);
        }
        let svc = service(db);
        let dtos = svc
            .get_base_item_dtos(&page, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();
        let fanart = ["tag:/shows/fanart.jpg".to_owned()];
        assert_eq!(dtos[0].backdrop_image_tags.as_deref(), Some(&fanart[..]));
        assert_eq!(
            dtos[1].parent_backdrop_image_tags.as_deref(),
            Some(&fanart[..])
        );
    }

    /// Audio → MusicAlbum → MusicArtist (by album-artist name): `AlbumId`,
    /// `AlbumPrimaryImageTag`, `AlbumNormalizationGain` from the album row
    /// (:1207-1222), the album's Logo as the parent logo, and the artist's
    /// backdrop as the parent backdrop — the artist does not inherit, so the
    /// walk stops there.
    #[tokio::test]
    async fn a_track_inherits_from_its_album_and_then_the_album_artist() {
        let db = test_db().await;
        let artist_id = Uuid::new_v4();
        let album_id = Uuid::new_v4();
        let track_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            artist_id,
            BaseItemKind::MusicArtist,
            "Parity Band",
            None,
        )
        .await;
        seed_folder_item(&db, album_id, BaseItemKind::MusicAlbum, "First Album", None).await;
        let mut album = fetch_item(&db, album_id).await;
        album.album_artists = Some("Parity Band".to_owned());
        album.lufs = Some(-14.0);
        save_item(&db, &album).await;
        seed_child_item(&db, track_id, BaseItemKind::Audio, "Track 01", album_id).await;
        seed_images(
            &db,
            album_id,
            &[
                image_info(
                    ImageType::Primary,
                    "/music/album/cover.jpg",
                    Some("album-primary"),
                ),
                image_info(ImageType::Logo, "/music/album/logo.png", None),
            ],
        )
        .await;
        seed_images(
            &db,
            artist_id,
            &[image_info(
                ImageType::Backdrop,
                "/music/artist/fanart.jpg",
                None,
            )],
        )
        .await;
        let artist = fetch_item(&db, artist_id).await;
        let track = fetch_item(&db, track_id).await;
        let svc = service_with(
            db,
            Arc::new(FakeLibrary {
                named_items: vec![artist],
                ..FakeLibrary::default()
            }),
        );
        let dto = svc
            .get_base_item_dto(&track, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.album_id, Some(album_id));
        assert_eq!(
            dto.album_primary_image_tag.as_deref(),
            Some("tag:/music/album/cover.jpg")
        );
        assert!((dto.album_normalization_gain.unwrap() - (-18.0 + 14.0)).abs() < 1e-6);
        assert_eq!(dto.parent_logo_item_id, Some(album_id));
        assert_eq!(
            dto.parent_logo_image_tag.as_deref(),
            Some("tag:/music/album/logo.png")
        );
        assert_eq!(dto.parent_backdrop_item_id, Some(artist_id));
        assert_eq!(
            dto.image_blur_hashes.as_ref().unwrap()[&ImageType::Primary]["tag:/music/album/cover.jpg"],
            "album-primary"
        );
    }

    /// A movie's walk ends at its library: the `CollectionFolder` does not
    /// inherit, its Thumb is guarded (`parent is not ICollectionFolder`,
    /// :1690) but its Logo and Backdrop are not — and on a tree scanned by
    /// Jellyfin (movie → physical `Folder` → `AggregateFolder`) the library
    /// is reached through `GetCollectionFolders`' `PhysicalLocationsList`
    /// match (:1594-1597).
    #[tokio::test]
    async fn a_movie_reaches_its_collection_folder_through_the_physical_root() {
        let db = test_db().await;
        let aggregate_id = Uuid::new_v4();
        let physical_id = Uuid::new_v4();
        let view_id = Uuid::new_v4();
        let movie_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            aggregate_id,
            BaseItemKind::AggregateFolder,
            "root",
            None,
        )
        .await;
        seed_folder_item(
            &db,
            physical_id,
            BaseItemKind::Folder,
            "movies",
            Some(aggregate_id),
        )
        .await;
        let mut physical = fetch_item(&db, physical_id).await;
        physical.path = Some("/media/movies".to_owned());
        save_item(&db, &physical).await;
        seed_item_with_data(
            &db,
            view_id,
            BaseItemKind::CollectionFolder,
            "Movies",
            r#"{"PhysicalLocationsList":["/config/root/default/Movies","/media/movies"]}"#,
        )
        .await;
        seed_child_item(
            &db,
            movie_id,
            BaseItemKind::Movie,
            "Burning Dance",
            physical_id,
        )
        .await;
        seed_images(
            &db,
            view_id,
            &[
                image_info(ImageType::Logo, "/views/movies/logo.png", None),
                image_info(ImageType::Thumb, "/views/movies/thumb.jpg", None),
                image_info(ImageType::Backdrop, "/views/movies/backdrop.jpg", None),
            ],
        )
        .await;
        let movie = fetch_item(&db, movie_id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&movie, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.parent_logo_item_id, Some(view_id));
        assert_eq!(dto.parent_backdrop_item_id, Some(view_id));
        assert_eq!(
            dto.parent_thumb_item_id, None,
            "a collection folder's thumb is never inherited"
        );
    }

    /// A `Series` does not inherit at all (`Series.cs:48`), whatever sits
    /// above it — and neither does a by-name row.
    #[tokio::test]
    async fn a_series_and_a_genre_inherit_nothing() {
        let db = test_db().await;
        let view_id = Uuid::new_v4();
        let series_id = Uuid::new_v4();
        let genre_id = Uuid::new_v4();
        seed_folder_item(&db, view_id, BaseItemKind::CollectionFolder, "Shows", None).await;
        seed_folder_item(
            &db,
            series_id,
            BaseItemKind::Series,
            "Series",
            Some(view_id),
        )
        .await;
        seed_folder_item(&db, genre_id, BaseItemKind::Genre, "Drama", Some(view_id)).await;
        seed_images(
            &db,
            view_id,
            &[image_info(ImageType::Logo, "/views/shows/logo.png", None)],
        )
        .await;
        let svc = service(db.clone());
        for id in [series_id, genre_id] {
            let item = fetch_item(&db, id).await;
            let dto = svc
                .get_base_item_dto(&item, &DtoOptions::default(), None, None)
                .await
                .unwrap();
            assert_eq!(dto.parent_logo_item_id, None, "{:?}", item.name);
        }
    }

    /// The playlists view shows its display parent's Primary image in place
    /// of its own (:1617-1630).
    #[tokio::test]
    async fn the_playlists_view_shows_its_display_parents_primary() {
        let db = test_db().await;
        let folder_id = Uuid::new_v4();
        let view_id = Uuid::new_v4();
        seed_folder_item(
            &db,
            folder_id,
            BaseItemKind::PlaylistsFolder,
            "Playlists",
            None,
        )
        .await;
        seed_item_with_data(
            &db,
            view_id,
            BaseItemKind::UserView,
            "Playlists",
            &format!(
                r#"{{"ViewType":"playlists","DisplayParentId":"{}"}}"#,
                folder_id.simple()
            ),
        )
        .await;
        seed_images(
            &db,
            folder_id,
            &[image_info(
                ImageType::Primary,
                "/playlists/folder.jpg",
                None,
            )],
        )
        .await;
        seed_images(
            &db,
            view_id,
            &[image_info(ImageType::Primary, "/views/playlists.jpg", None)],
        )
        .await;
        let view = fetch_item(&db, view_id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&view, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.parent_primary_image_item_id, Some(folder_id));
        assert_eq!(
            dto.parent_primary_image_tag.as_deref(),
            Some("tag:/playlists/folder.jpg")
        );
        assert!(
            !dto.image_tags
                .as_ref()
                .unwrap()
                .contains_key(&ImageType::Primary),
            "its own Primary is removed"
        );
    }

    /// `GetPrimaryImageAspectRatio` (:1745-1775) answers the kind's default
    /// (`Series` 2/3, `BaseItem` 0) for a remote image or an unreadable one,
    /// and null only when there is no primary at all.
    #[tokio::test]
    async fn primary_aspect_ratio_falls_back_to_the_kinds_default() {
        let db = test_db().await;
        let series_id = Uuid::new_v4();
        let book_id = Uuid::new_v4();
        seed_folder_item(&db, series_id, BaseItemKind::Series, "Remote", None).await;
        seed_named_item(&db, book_id, BaseItemKind::Book, "Remote Book").await;
        for id in [series_id, book_id] {
            seed_images(
                &db,
                id,
                &[image_info(
                    ImageType::Primary,
                    "https://img.example/poster.jpg",
                    None,
                )],
            )
            .await;
        }
        let svc = service(db.clone());
        let options = DtoOptions {
            fields: vec![ItemFields::PrimaryImageAspectRatio],
            ..DtoOptions::default()
        };
        let series = fetch_item(&db, series_id).await;
        let dto = svc
            .get_base_item_dto(&series, &options, None, None)
            .await
            .unwrap();
        assert!((dto.primary_image_aspect_ratio.unwrap() - 2.0 / 3.0).abs() < 1e-9);
        let book = fetch_item(&db, book_id).await;
        let dto = svc
            .get_base_item_dto(&book, &options, None, None)
            .await
            .unwrap();
        assert_eq!(dto.primary_image_aspect_ratio, Some(0.0));
    }

    /// `DisplayPreferencesId` keys display prefs by TYPE, not by item.
    ///
    /// Port of `BaseItem.DisplayPreferencesId` (v10.11.8
    /// MediaBrowser.Controller/Entities/BaseItem.cs:243-251):
    /// `thisType == typeof(Folder) ? Id : thisType.FullName.GetMD5()`, with
    /// `CollectionFolder` overriding back to `Id` (CollectionFolder.cs:55).
    /// The expected hashes were reproduced against a live Jellyfin 10.11.8.
    #[tokio::test]
    async fn display_preferences_are_keyed_by_type_not_by_item() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        let other_movie = Uuid::new_v4();
        let library = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "Solaris").await;
        seed_named_item(&db, other_movie, BaseItemKind::Movie, "Stalker").await;
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, "Movies").await;
        let rows = vec![
            fetch_item(&db, movie).await,
            fetch_item(&db, other_movie).await,
            fetch_item(&db, library).await,
        ];

        let svc = FerrofinDtoService::new(
            db,
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(RecordingChapters::default()) as Arc<dyn ChapterManager>,
            Arc::new(FakeTrickplay),
        );
        let options = DtoOptions {
            fields: vec![ItemFields::DisplayPreferencesId],
            ..DtoOptions::default()
        };
        let dtos = svc
            .get_base_item_dtos(&rows, &options, None, None, true)
            .await
            .expect("dtos");

        // Two different films share one key — that is the whole point of the
        // type-keyed rule, and what makes a view's chosen sort stick.
        assert_eq!(
            dtos[0].display_preferences_id.as_deref(),
            Some("dbf7709c41faaa746463d67978eb863d"),
            "MD5(UTF-16LE(\"MediaBrowser.Controller.Entities.Movies.Movie\")) as a .NET Guid"
        );
        assert_eq!(
            dtos[1].display_preferences_id,
            dtos[0].display_preferences_id
        );
        // A CollectionFolder overrides back to its own id.
        assert_eq!(
            dtos[2].display_preferences_id.as_deref(),
            Some(library.simple().to_string().as_str())
        );
    }

    #[tokio::test]
    async fn a_page_that_cannot_own_media_sources_is_never_asked_for_them() {
        let db = test_db().await;
        let folder = Uuid::new_v4();
        let person = Uuid::new_v4();
        let movie = Uuid::new_v4();
        seed_named_item(&db, folder, BaseItemKind::CollectionFolder, "Movies").await;
        seed_named_item(&db, person, BaseItemKind::Person, "Ada").await;
        seed_named_item(&db, movie, BaseItemKind::Movie, "Solaris").await;
        let folder_row = fetch_item(&db, folder).await;
        let person_row = fetch_item(&db, person).await;
        let movie_row = fetch_item(&db, movie).await;

        let chapters = Arc::new(RecordingChapters::default());
        let svc = FerrofinDtoService::new(
            db,
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(FakeUserData),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::clone(&chapters) as Arc<dyn ChapterManager>,
            Arc::new(FakeTrickplay),
        );

        svc.get_base_item_dtos(
            &[folder_row.clone(), person_row.clone()],
            &DtoOptions::default(),
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert!(
            chapters.batches.lock().unwrap().is_empty(),
            "a page of only folders/people must not query chapters at all"
        );

        // A mixed page still asks — but only for the rows that can answer.
        svc.get_base_item_dtos(
            &[folder_row, movie_row, person_row],
            &DtoOptions::default(),
            None,
            None,
            true,
        )
        .await
        .unwrap();
        let batches = chapters.batches.lock().unwrap().clone();
        assert_eq!(
            batches,
            vec![vec![movie]],
            "only the movie can own chapters"
        );
    }

    // Clients gate the chapter-thumbnail request on `ImageTag`; without it the
    // extracted images are never fetched, however well the extraction ran.
    #[tokio::test]
    async fn chapter_dtos_carry_an_image_tag_when_a_thumbnail_exists() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Chaptered").await;
        let mut item = fetch_item(&db, id).await;
        let root = tempfile::tempdir().expect("tmp");
        let paths = crate::app_paths::test_paths(root.path());
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(&*paths);
        let svc = service_with_chapters(db)
            .with_virtual_paths(VirtualPathExpander::from_paths(Arc::clone(&paths)));

        // `ChapterRepository.Map(chapter, e.Item.Path)` → `GetImageCacheTag(
        // baseItemPath, chapter.ImageDateModified)` (gl-849): the item's path,
        // not the thumbnail's, as upstream stores it — a recording under the
        // data directory as `%AppDataPath%/…` (`ReverseVirtualPath`), whether
        // the row holds the token or the resolved path.
        for (stored, hashed) in [
            ("/media/movies/Chaptered.mkv", "/media/movies/Chaptered.mkv"),
            (
                "%AppDataPath%/livetv/recordings/Chaptered.ts",
                "%AppDataPath%/livetv/recordings/Chaptered.ts",
            ),
            (
                &*format!("{data}/livetv/recordings/Chaptered.ts"),
                "%AppDataPath%/livetv/recordings/Chaptered.ts",
            ),
        ] {
            item.path = Some(stored.to_owned());
            let dto = svc
                .get_base_item_dto(&item, &DtoOptions::default(), None, None)
                .await
                .unwrap();
            let chapters = dto.chapters.expect("chapters requested by default");
            assert_eq!(chapters.len(), 2);
            assert_eq!(
                chapters[0].image_tag.as_deref(),
                Some(format!("path:{hashed}@0").as_str()),
                "{stored}"
            );
            // A chapter with no extracted image carries no tag.
            assert_eq!(chapters[1].image_tag, None);
        }
    }

    #[tokio::test]
    async fn remote_trailers_come_from_the_data_blob() {
        // jellyfin-web's Trailer button is gated on RemoteTrailers.length; the
        // scan writes them into `Data` (Jellyfin's only home for them).
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Solaris").await;
        let mut item = fetch_item(&db, id).await;
        item.data = Some(
            r#"{"RemoteTrailers":[{"Url":"https://www.youtube.com/watch?v=abc","Name":"Trailer"}]}"#
                .to_owned(),
        );
        let svc = service(db);

        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        let trailers = dto.remote_trailers.expect("field requested by default");
        assert_eq!(trailers.len(), 1);
        assert_eq!(
            trailers[0].url.as_deref(),
            Some("https://www.youtube.com/watch?v=abc")
        );
        assert_eq!(trailers[0].name.as_deref(), Some("Trailer"));

        // Not requested → the field stays absent.
        let no_fields = DtoOptions {
            fields: vec![],
            ..DtoOptions::default()
        };
        let bare = svc
            .get_base_item_dto(&item, &no_fields, None, None)
            .await
            .unwrap();
        assert!(bare.remote_trailers.is_none());
    }

    #[tokio::test]
    async fn maps_core_scalar_fields() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Inception").await;
        sql::query(
            r#"UPDATE "BaseItems" SET "ProductionYear" = 2010, "RunTimeTicks" = 88000000,
               "Overview" = 'A thief', "OfficialRating" = 'PG-13' WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .execute(db.writer())
        .await
        .unwrap();

        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.id, id);
        assert_eq!(dto.name.as_deref(), Some("Inception"));
        assert_eq!(dto.type_, BaseItemKind::Movie);
        assert_eq!(dto.production_year, Some(2010));
        assert_eq!(dto.run_time_ticks, Some(88_000_000));
        assert_eq!(dto.overview.as_deref(), Some("A thief"));
        assert_eq!(dto.official_rating.as_deref(), Some("PG-13"));
        assert_eq!(dto.server_id.as_deref(), Some("server-1"));
    }

    #[tokio::test]
    async fn honors_field_toggles() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Inception").await;
        sql::query(r#"UPDATE "BaseItems" SET "Overview" = 'A thief' WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .execute(db.writer())
            .await
            .unwrap();
        let item = fetch_item(&db, id).await;
        let svc = service(db);

        // Overview omitted when its field is not requested.
        let options = DtoOptions::with_all_fields(false);
        let dto = svc
            .get_base_item_dto(&item, &options, None, None)
            .await
            .unwrap();
        assert!(dto.overview.is_none());
        // Name is always mapped (it has no gating field).
        assert_eq!(dto.name.as_deref(), Some("Inception"));
    }

    #[tokio::test]
    async fn maps_genres_and_tags_from_pipe_columns() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        sql::query(
            r#"UPDATE "BaseItems" SET "Genres" = 'Action|Sci-Fi', "Tags" = 'imax|4k'
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .execute(db.writer())
        .await
        .unwrap();
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(
            dto.genres,
            Some(vec!["Action".to_owned(), "Sci-Fi".to_owned()])
        );
        assert_eq!(dto.genre_items.as_ref().unwrap().len(), 2);
        assert_eq!(dto.tags, Some(vec!["imax".to_owned(), "4k".to_owned()]));
    }

    /// `DtoService.cs:443-456`: a recording in progress is a `Recording` with
    /// no download and no run time, and an episode takes its series' name.
    #[test]
    fn a_recording_in_progress_is_a_recording_named_by_its_series() {
        let mut episode = BaseItemDto {
            type_: BaseItemKind::Episode,
            name: Some("Pilot".to_owned()),
            series_name: Some("The Show".to_owned()),
            run_time_ticks: Some(36_000_000_000),
            can_download: Some(true),
            media_sources: Some(vec![ferrofin_model::dto::MediaSourceInfo::default()]),
            ..BaseItemDto::default()
        };
        super::as_recording_in_progress(&mut episode);
        assert_eq!(
            episode.media_sources.as_deref().unwrap()[0].type_,
            ferrofin_model::dto::MediaSourceType::Placeholder
        );
        assert_eq!(episode.type_, BaseItemKind::Recording);
        assert_eq!(episode.can_download, Some(false));
        assert_eq!(episode.run_time_ticks, None);
        assert_eq!(episode.name.as_deref(), Some("The Show"));
        assert_eq!(episode.episode_title.as_deref(), Some("Pilot"));

        let mut movie = BaseItemDto {
            type_: BaseItemKind::Movie,
            name: Some("Evening Movie".to_owned()),
            series_name: Some(String::new()),
            ..BaseItemDto::default()
        };
        super::as_recording_in_progress(&mut movie);
        assert_eq!(movie.type_, BaseItemKind::Recording);
        assert_eq!(
            movie.can_download,
            Some(false),
            "set whatever fields were asked"
        );
        assert_eq!(movie.name.as_deref(), Some("Evening Movie"));
        assert_eq!(movie.episode_title, None);
    }

    #[tokio::test]
    async fn video_dto_emits_has_subtitles_and_policy_gated_can_flags() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Subbed").await;
        crate::test_support::set_item_path(&db, id, "/media/Subbed.mkv").await;
        let item = fetch_item(&db, id).await;
        let user = crate::test_support::seed_user(&db, Uuid::from_u128(0x99)).await;
        let svc = service(db);

        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), Some(&user), None)
            .await
            .unwrap();
        // The subtitle-presence prefetch marks this video (C# emits the flag
        // outside the ItemFields system, only when true).
        assert_eq!(dto.has_subtitles, Some(true));
        // CanDelete/CanDownload gate on the user's content permissions
        // (EnableContentDeletion granted, EnableContentDownloading denied in
        // the fake), not just the file-level fact.
        assert_eq!(dto.can_delete, Some(true));
        assert_eq!(dto.can_download, Some(false));
    }

    /// `HasSubtitles` is read out of the page's already-prefetched streams, not
    /// bought with a second ids-only query — that query was the second-costliest
    /// statement on `/Items/Suggestions`.
    ///
    /// The fake's `get_item_ids_with_subtitles` reports EVERY id as subtitled,
    /// so a projection that still asked it would mark `bare` subtitled too. The
    /// per-item answer must therefore come from the streams themselves.
    #[tokio::test]
    async fn has_subtitles_reads_the_prefetched_streams_not_a_second_query() {
        let db = test_db().await;
        let subbed = Uuid::from_u128(0x5B01);
        let bare = Uuid::from_u128(0x5B02);
        seed_named_item(&db, subbed, BaseItemKind::Movie, "Subbed").await;
        seed_named_item(&db, bare, BaseItemKind::Movie, "Bare").await;
        let items = vec![fetch_item(&db, subbed).await, fetch_item(&db, bare).await];
        let svc = service_with_sources(
            db,
            FakeSources {
                without_subtitles: std::iter::once(bare).collect(),
                ..FakeSources::default()
            },
        );

        let dtos = svc
            .get_base_item_dtos(&items, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();

        assert_eq!(dtos[0].has_subtitles, Some(true), "subtitle stream present");
        assert_eq!(
            dtos[1].has_subtitles, None,
            "no subtitle stream on the page"
        );
    }

    /// C# `DtoService`: `if (item is Audio audio) dto.HasLyrics = audio
    /// .GetMediaStreams().Any(s => s.Type == MediaStreamType.Lyric);` — on
    /// EVERY audio DTO, `false` included, and never on a video. Ferrofin omitted
    /// the key entirely, so jellyfin-web saw no lyrics on any track.
    #[tokio::test]
    async fn audio_dtos_emit_has_lyrics_both_ways_and_videos_do_not() {
        let db = test_db().await;
        let with = Uuid::from_u128(0x5C01);
        let without = Uuid::from_u128(0x5C02);
        let movie = Uuid::from_u128(0x5C03);
        seed_named_item(&db, with, BaseItemKind::Audio, "Lyric Track").await;
        seed_named_item(&db, without, BaseItemKind::Audio, "Bare Track").await;
        seed_named_item(&db, movie, BaseItemKind::Movie, "Film").await;
        let items = vec![
            fetch_item(&db, with).await,
            fetch_item(&db, without).await,
            fetch_item(&db, movie).await,
        ];
        let svc = service_with_sources(
            db,
            FakeSources {
                with_lyrics: std::iter::once(with).collect(),
                ..FakeSources::default()
            },
        );

        // Streams prefetched (all fields): the answer is read off them.
        let dtos = svc
            .get_base_item_dtos(&items, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();
        assert_eq!(dtos[0].has_lyrics, Some(true));
        assert_eq!(
            dtos[1].has_lyrics,
            Some(false),
            "emitted as false, not omitted"
        );
        assert_eq!(dtos[2].has_lyrics, None, "a video is not an Audio");

        // Nothing prefetched: the ids-only query answers instead.
        let lean = DtoOptions::with_all_fields(false);
        let lean_dtos = svc
            .get_base_item_dtos(&items, &lean, None, None, true)
            .await
            .unwrap();
        assert_eq!(lean_dtos[0].has_lyrics, Some(true));
        assert_eq!(lean_dtos[1].has_lyrics, Some(false));
        assert_eq!(lean_dtos[2].has_lyrics, None);
    }

    /// v12 DtoService.cs:633-636, inside `AttachUserSpecificInfo`'s
    /// `if (item.IsFolder)`: `CumulativeRunTimeTicks` IS the folder's own
    /// `RunTimeTicks` column (the sum `MetadataService.UpdateCumulativeRunTimeTicks`
    /// wrote at scan time), field-gated, only for folders, and only for a user.
    #[tokio::test]
    async fn a_folder_dto_emits_cumulative_run_time_ticks_from_its_own_column() {
        let db = test_db().await;
        let album = Uuid::from_u128(0x5D01);
        let track = Uuid::from_u128(0x5D02);
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Album").await;
        seed_named_item(&db, track, BaseItemKind::Audio, "Track").await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let svc = service_with_sources(db.clone(), FakeSources::default());
        let mut album_row = fetch_item(&db, album).await;
        album_row.is_folder = true;
        album_row.run_time_ticks = Some(60_000_000);
        let mut track_row = fetch_item(&db, track).await;
        track_row.run_time_ticks = Some(20_000_000);
        let items = vec![album_row, track_row];

        let dtos = svc
            .get_base_item_dtos(&items, &DtoOptions::default(), Some(&user), None, true)
            .await
            .unwrap();
        assert_eq!(dtos[0].cumulative_run_time_ticks, Some(60_000_000));
        assert_eq!(dtos[0].run_time_ticks, Some(60_000_000), "and RunTimeTicks");
        assert_eq!(
            dtos[1].cumulative_run_time_ticks, None,
            "not a folder, so no cumulative field"
        );

        // Field-gated, unlike `RunTimeTicks`.
        let lean = DtoOptions::with_all_fields(false);
        let dtos = svc
            .get_base_item_dtos(&items, &lean, Some(&user), None, true)
            .await
            .unwrap();
        assert_eq!(dtos[0].cumulative_run_time_ticks, None);
        assert_eq!(dtos[0].run_time_ticks, Some(60_000_000));
    }

    /// C# `DtoService.cs:421`: `if (item is Audio audio) { dto.HasLyrics =
    /// audio.GetMediaStreams().Any(s => s.Type == MediaStreamType.Lyric); }` —
    /// assigned for EVERY Audio DTO, true or false, outside the `ItemFields`
    /// system. Ferrofin never assigned it at all, so `HasLyrics` was missing
    /// from every audio response Jellyfin sends it on.
    #[tokio::test]
    async fn audio_dto_emits_has_lyrics_from_the_prefetched_streams() {
        let db = test_db().await;
        let sung = Uuid::from_u128(0x5C01);
        let bare = Uuid::from_u128(0x5C02);
        let movie = Uuid::from_u128(0x5C03);
        seed_named_item(&db, sung, BaseItemKind::Audio, "Sung").await;
        seed_named_item(&db, bare, BaseItemKind::Audio, "Bare").await;
        seed_named_item(&db, movie, BaseItemKind::Movie, "A Movie").await;
        let items = vec![
            fetch_item(&db, sung).await,
            fetch_item(&db, bare).await,
            fetch_item(&db, movie).await,
        ];
        let svc = service_with_sources(
            db,
            FakeSources {
                with_lyrics: std::iter::once(sung).collect(),
                ..FakeSources::default()
            },
        );

        let dtos = svc
            .get_base_item_dtos(&items, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();

        assert_eq!(dtos[0].has_lyrics, Some(true), "lyric stream present");
        // False, not absent: Jellyfin sends `"HasLyrics": false` on a plain track.
        assert_eq!(dtos[1].has_lyrics, Some(false));
        assert_eq!(dtos[2].has_lyrics, None, "not an Audio item");
    }

    /// The lean-DTO path: with no stream field requested nothing is prefetched,
    /// so the ids-only lyric query is the answer — and `HasLyrics` must still be
    /// emitted, because C# does not gate it on `ItemFields`.
    ///
    /// Asserted in BOTH directions on purpose. The fake filters like the real
    /// repository, so a projection that (wrongly) read the prefetched stream map
    /// would find it empty here and answer `false` for the sung track — which is
    /// exactly what the positive assertion catches.
    #[tokio::test]
    async fn has_lyrics_falls_back_to_the_query_when_streams_are_not_prefetched() {
        let db = test_db().await;
        let sung = Uuid::from_u128(0x5C04);
        let bare = Uuid::from_u128(0x5C05);
        seed_named_item(&db, sung, BaseItemKind::Audio, "Sung").await;
        seed_named_item(&db, bare, BaseItemKind::Audio, "Bare").await;
        let items = vec![fetch_item(&db, sung).await, fetch_item(&db, bare).await];
        let svc = service_with_sources(
            db,
            FakeSources {
                with_lyrics: std::iter::once(sung).collect(),
                ..FakeSources::default()
            },
        );

        let lean = DtoOptions::with_all_fields(false);
        let dtos = svc
            .get_base_item_dtos(&items, &lean, None, None, true)
            .await
            .unwrap();

        assert_eq!(
            dtos[0].has_lyrics,
            Some(true),
            "the ids-only probe answered"
        );
        assert_eq!(dtos[1].has_lyrics, Some(false), "false, not absent");
    }

    /// With no stream-bearing field requested nothing is prefetched to read, so
    /// the ids-only query is still the answer — dropping it outright would nil
    /// `HasSubtitles` for every caller asking for a lean DTO.
    #[tokio::test]
    async fn has_subtitles_falls_back_to_the_query_when_streams_are_not_prefetched() {
        let db = test_db().await;
        let bare = Uuid::from_u128(0x5B03);
        seed_named_item(&db, bare, BaseItemKind::Movie, "Bare").await;
        let items = vec![fetch_item(&db, bare).await];
        let svc = service_with_sources(
            db,
            FakeSources {
                without_subtitles: std::iter::once(bare).collect(),
                ..FakeSources::default()
            },
        );

        // No MediaStreams/MediaSources field → no stream batch was loaded.
        let lean = DtoOptions::with_all_fields(false);
        let dtos = svc
            .get_base_item_dtos(&items, &lean, None, None, true)
            .await
            .unwrap();

        assert_eq!(
            dtos[0].has_subtitles,
            Some(true),
            "the ids-only query still answers when nothing was prefetched"
        );
    }

    #[tokio::test]
    async fn download_eligibility_agrees_between_endpoint_single_and_page_dtos() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Download").await;
        let original = fetch_item(&db, id).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::CanDownload],
            enable_images: false,
            enable_user_data: false,
            ..DtoOptions::default()
        };
        for (kind, path, data, expected) in [
            (BaseItemKind::Movie, Some("/media/a.mkv"), None, true),
            (
                BaseItemKind::Movie,
                Some("https://cdn.example/a.mkv"),
                None,
                false,
            ),
            (
                BaseItemKind::Video,
                Some("/media/disc"),
                Some(r#"{"VideoType":"Dvd"}"#),
                false,
            ),
            (
                BaseItemKind::Movie,
                Some("/media/disc"),
                Some(r#"{"VideoType":3}"#),
                false,
            ),
            (
                BaseItemKind::Video,
                Some("/media/a.iso"),
                Some(r#"{"VideoType":"Iso"}"#),
                true,
            ),
            (BaseItemKind::Audio, Some("/media/a.flac"), None, true),
            (
                BaseItemKind::Audio,
                Some("https://cdn.example/a.flac"),
                None,
                false,
            ),
            (BaseItemKind::AudioBook, Some("/media/a.m4b"), None, true),
            (BaseItemKind::Book, Some("/media/a.epub"), None, true),
            (BaseItemKind::Book, None, None, false),
            (
                BaseItemKind::Photo,
                Some("https://cdn.example/a.jpg"),
                None,
                true,
            ),
            (BaseItemKind::Folder, Some("/media"), None, false),
            (BaseItemKind::Playlist, Some("/media/a.m3u"), None, false),
            (
                BaseItemKind::LiveTvChannel,
                Some("/media/a.ts"),
                None,
                false,
            ),
        ] {
            let mut item = original.clone();
            item.type_ = crate::item_type_lookup::stored_type_name(kind)
                .unwrap()
                .to_owned();
            item.path = path.map(str::to_owned);
            item.data = data.map(str::to_owned);
            assert_eq!(
                svc.can_download(&item).await.unwrap(),
                expected,
                "{kind:?} {path:?}"
            );
            let single = svc
                .get_base_item_dto(&item, &options, None, None)
                .await
                .unwrap();
            let page = svc
                .get_base_item_dtos(&[item], &options, None, None, true)
                .await
                .unwrap();
            assert_eq!(single.can_download, Some(expected));
            assert_eq!(page[0].can_download, Some(expected));
        }
    }

    /// `DtoService.AttachBasicFields` (v12.2 :1138, :1290, :842-860): a video
    /// carries its stored `AspectRatio`, and `IsPlaceHolder` only when true;
    /// a music video its `Album` and the id of the `MusicAlbum` of that name,
    /// on the single and the page path alike.
    #[tokio::test]
    async fn videos_carry_aspect_ratio_place_holder_and_music_video_album() {
        let db = test_db().await;
        let (wide, stub, clip, album) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_named_item(&db, wide, BaseItemKind::Movie, "Wide").await;
        seed_named_item(&db, stub, BaseItemKind::Movie, "Stub").await;
        seed_named_item(&db, clip, BaseItemKind::MusicVideo, "Clip").await;
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Greatest Hits").await;
        crate::test_support::set_clean_name(&db, album, "Greatest Hits").await;
        let mut wide = fetch_item(&db, wide).await;
        wide.data = Some(r#"{"AspectRatio":"2.35:1"}"#.to_owned());
        let mut stub = fetch_item(&db, stub).await;
        stub.data = Some(r#"{"VideoType":"Dvd","IsPlaceHolder":true}"#.to_owned());
        let mut clip = fetch_item(&db, clip).await;
        clip.album = Some("Greatest Hits".to_owned());
        let svc = service(db);
        let options = DtoOptions {
            enable_images: false,
            enable_user_data: false,
            ..DtoOptions::default()
        };

        let page = svc
            .get_base_item_dtos(
                &[wide.clone(), stub, clip.clone()],
                &options,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(page[0].aspect_ratio.as_deref(), Some("2.35:1"));
        assert_eq!(page[0].is_place_holder, None, "only a placeholder says so");
        assert_eq!(page[1].is_place_holder, Some(true));
        assert_eq!(page[1].aspect_ratio, None);
        assert_eq!(page[2].album.as_deref(), Some("Greatest Hits"));
        assert_eq!(page[2].album_id, Some(album));

        let single = svc
            .get_base_item_dto(&clip, &options, None, None)
            .await
            .unwrap();
        assert_eq!(single.album_id, Some(album));
        clip.album = Some("No Such Album".to_owned());
        let single = svc
            .get_base_item_dto(&clip, &options, None, None)
            .await
            .unwrap();
        assert_eq!(single.album.as_deref(), Some("No Such Album"));
        assert_eq!(single.album_id, None, "no album of that name, no id");
    }

    #[tokio::test]
    async fn can_delete_true_for_non_virtual_item() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        crate::test_support::set_item_path(&db, id, "/media/M.mkv").await;
        let item = fetch_item(&db, id).await;
        assert!(!item.is_virtual_item, "seeded item is a real file item");
        let svc = service(db.clone());
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.can_delete, Some(true));

        // `BaseItem.CanDelete() => IsFileProtocol`: a row with no path, or a
        // streamed one, has nothing to delete.
        for path in [None, Some("https://cdn.example/m.mkv")] {
            let other = Uuid::new_v4();
            seed_named_item(&db, other, BaseItemKind::Movie, "N").await;
            if let Some(path) = path {
                crate::test_support::set_item_path(&db, other, path).await;
            }
            let item = fetch_item(&db, other).await;
            let dto = svc
                .get_base_item_dto(&item, &DtoOptions::default(), None, None)
                .await
                .unwrap();
            assert_eq!(dto.can_delete, Some(false), "{path:?}");
        }
    }

    /// `MusicArtist.IsFolder => !IsAccessedByName` (v12.2 MusicArtist.cs:30-33):
    /// a by-name artist's DTO carries no `IsFolder`, even from a row an earlier
    /// build stored as a folder; an artist directory under a library is one.
    #[tokio::test]
    async fn only_a_parented_artist_is_a_folder() {
        let db = test_db().await;
        let (library, by_name, directory) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_folder_item(&db, library, BaseItemKind::CollectionFolder, "Music", None).await;
        seed_folder_item(&db, by_name, BaseItemKind::MusicArtist, "By name", None).await;
        seed_folder_item(
            &db,
            directory,
            BaseItemKind::MusicArtist,
            "Dir",
            Some(library),
        )
        .await;
        let svc = service(db.clone());
        for (id, expected) in [(by_name, None), (directory, Some(true))] {
            let dto = svc
                .get_base_item_dto(
                    &fetch_item(&db, id).await,
                    &DtoOptions::default(),
                    None,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(dto.is_folder, expected, "{:?}", dto.name);
        }
    }

    #[tokio::test]
    async fn by_name_item_shape_matches_jellyfin() {
        // Genre/Studio/Person are `BaseItem` (not folders, not IHasMediaSources) in
        // Jellyfin: IsFolder omitted, CanDelete/CanDownload false, no MediaSources.
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Genre, "Drama").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.is_folder, None, "by-name item is not a folder");
        assert_eq!(dto.can_delete, Some(false));
        assert_eq!(dto.can_download, Some(false));
        assert_eq!(
            dto.sort_name.as_deref(),
            Some("drama"),
            "SortName derives from the name when unstored (like C#)"
        );
        assert!(
            dto.media_sources.is_none(),
            "by-name item has no media source; got {:?}",
            dto.media_sources
        );
    }

    #[tokio::test]
    async fn maps_provider_ids_and_external_urls() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        seed_provider_id(&db, id, "Imdb", "tt1375666").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.provider_ids.as_ref().unwrap()["Imdb"], "tt1375666");
        assert_eq!(dto.external_urls.as_ref().unwrap().len(), 1);
    }

    /// What a user has hidden is hidden from that user alone, wherever it is
    /// shown, until they watched it.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_covered_item_hides_its_details_until_it_is_watched() {
        use crate::test_support::{seed_named_user, seed_user_data};
        use ferrofin_traits::page_rules::HiddenItems;
        use ferrofin_traits::plugins::{PluginDescriptor, PluginManager as _, RegisteredPlugin};

        const ALL: HiddenDetails = HiddenDetails {
            title: true,
            description: true,
            cast: true,
            chapters: true,
            images: true,
        };
        let db = test_db().await;
        let (alice_id, ben_id) = (Uuid::new_v4(), Uuid::new_v4());
        let alice = seed_named_user(&db, alice_id, "alice").await;
        let ben = seed_named_user(&db, ben_id, "ben").await;
        let (episode, season, series) = seed_episode_tree(&db).await;
        let episode = Uuid::parse_str(&episode.id).unwrap();
        let [film, version, other] = [(); 3].map(|()| Uuid::new_v4());
        for id in [film, version, other] {
            seed_named_item(&db, id, BaseItemKind::Movie, "The Butler Did It").await;
        }
        link_alternate_version(&db, version, film).await;
        let ids = [series, season, episode, film, version, other];
        let rows = async || {
            let mut rows = Vec::new();
            for id in ids {
                rows.push(fetch_item(&db, id).await);
            }
            rows
        };
        for mut row in rows().await {
            row.index_number = Some(5);
            row.parent_index_number = Some(5);
            row.season_name = Some("The Drowning".to_owned());
            row.original_title = Some("Hemlig".to_owned());
            row.forced_sort_name = Some("secret, sour".to_owned());
            row.overview = Some("The butler did it.".to_owned());
            row.tagline = Some("Who did it?".to_owned());
            save_item(&db, &row).await;
        }
        let rows = rows().await;

        let dir = tempfile::tempdir().unwrap();
        let descriptor = PluginDescriptor {
            id: Uuid::from_u128(1),
            enabled: true,
            ..PluginDescriptor::default()
        };
        let plugins = Arc::new(crate::plugin_manager::FerrofinPluginManager::new(
            vec![RegisteredPlugin::new(descriptor, None)],
            dir.path().to_path_buf(),
        ));
        let store = Arc::new(crate::page_rules::FerrofinPageRuleStore::new(
            plugins.clone(),
        ));
        store.add_plugin(Uuid::from_u128(1), PageRules::default(), Arc::new(|| true));
        let (svc, _tmp) = service_with_real_permissions(&db).await;
        let svc = svc.with_page_rules(store.clone());
        let options = DtoOptions::with_all_fields(true);
        let page = async |user: Option<&UserEntity>, options: &DtoOptions| {
            svc.get_base_item_dtos(&rows, options, user, None, true)
                .await
                .unwrap()
        };
        let shown = page(Some(&alice), &options).await;
        let to_ben = page(Some(&ben), &options).await;
        let to_nobody = page(None, &options).await;

        store.set_hidden_items(
            Uuid::from_u128(1),
            alice_id,
            HiddenItems::from([(series, ALL), (film, ALL)]),
        );
        let hidden = page(Some(&alice), &options).await;
        let names = |page: &[BaseItemDto]| -> Vec<String> {
            page.iter().map(|dto| dto.name.clone().unwrap()).collect()
        };
        assert_eq!(
            names(&hidden),
            [
                // Named by the rule: she has to find it.
                "The Cold Ocean",
                "Season 5",
                "Episode 5",
                "Movie",
                "Movie",
                "The Butler Did It",
            ]
        );
        for at in [0, 5] {
            assert_eq!(hidden[at], shown[at]);
        }
        for dto in &hidden[1..5] {
            assert_eq!(dto.original_title, None);
            assert_eq!(dto.forced_sort_name, None);
            assert_eq!(dto.overview, None);
            assert_eq!(dto.taglines.as_deref(), Some(&[][..]));
        }
        assert_eq!(hidden[2].sort_name.as_deref(), Some("episode 0000000005"));
        assert_eq!(hidden[2].season_name.as_deref(), Some("Season 5"));
        assert_eq!(hidden[2].series_name, shown[2].series_name);
        // An item alone, and one nobody asked the watched state of.
        let alone = svc.get_base_item_dto(&rows[2], &options, Some(&alice), None);
        assert_eq!(alone.await.unwrap(), hidden[2]);
        let bare = DtoOptions {
            enable_user_data: false,
            ..DtoOptions::with_all_fields(false)
        };
        let without = page(Some(&alice), &bare).await;
        assert_eq!(names(&without), names(&hidden));
        assert!(without.iter().all(|dto| dto.user_data.is_none()));
        // A season that was only announced has nothing to watch: it counts as
        // played, and nobody watched it.
        let nothing = FakeCounts {
            played: 0,
            total: 0,
            ..FakeCounts::default()
        };
        let announced = service_with_counts(db.clone(), nothing)
            .with_page_rules(store.clone())
            .get_base_item_dto(&rows[1], &options, Some(&alice), None)
            .await
            .unwrap();
        assert!(announced.user_data.unwrap().played);
        assert_eq!(announced.name.as_deref(), Some("Season 5"));
        // Everyone else sees what they saw.
        assert_eq!(page(Some(&ben), &options).await, to_ben);
        assert_eq!(page(None, &options).await, to_nobody);

        // One of the two alone.
        let title = HiddenDetails {
            description: false,
            ..ALL
        };
        let description = HiddenDetails {
            title: false,
            ..ALL
        };
        let rules = HiddenItems::from([(episode, title), (film, description)]);
        store.set_hidden_items(Uuid::from_u128(1), alice_id, rules);
        let hidden = page(Some(&alice), &options).await;
        assert_eq!(hidden[1].name.as_deref(), Some("Season 1"));
        assert_eq!(hidden[2].name.as_deref(), Some("Episode 5"));
        assert_eq!(hidden[2].overview, shown[2].overview);
        assert_eq!(hidden[2].taglines, shown[2].taglines);
        assert_eq!(hidden[3].name, shown[3].name);
        assert_eq!(hidden[3].original_title, shown[3].original_title);
        assert_eq!(hidden[3].overview, None);

        // Asked without a page: the same, item by item.
        let asked = async |user| svc.hidden_from(&rows, user).await.unwrap();
        let none = HiddenDetails::default();
        assert_eq!(
            asked(&alice).await,
            [none, none, title, description, description, none]
        );
        assert_eq!(asked(&ben).await, [none; 6]);
        let found = svc.with_titles_shown(rows.clone(), &alice).await.unwrap();
        let found: Vec<_> = found.iter().map(|row| row.id.clone()).collect();
        let [series, season, _, film, version, other] =
            [0, 1, 2, 3, 4, 5].map(|at| rows[at].id.clone());
        assert_eq!(found, [series, season, film, version, other]);

        seed_user_data(&db, alice_id, episode, true, None).await;
        for options in [&options, &bare] {
            let watched = page(Some(&alice), options).await;
            assert_eq!(names(&watched)[2], "Sour Secret");
        }
        assert_eq!(asked(&alice).await[2], none);

        plugins.disable_plugin(Uuid::from_u128(1)).await.unwrap();
        assert_eq!(names(&page(Some(&alice), &options).await), names(&shown));
    }

    /// The rest of a response that tells what is hidden: who is in it, its
    /// chapters, and the names of its files and trailers.
    #[test]
    fn each_part_of_a_response_is_hidden_alone() {
        use ferrofin_model::dto::BaseItemPerson;
        let row = BaseItemEntity {
            name: Some("Sour Secret".to_owned()),
            type_: BaseItemKind::Movie.stored_type_name().unwrap().to_owned(),
            ..BaseItemEntity::default()
        };
        let stream = ferrofin_model::entities_media::MediaStream {
            path: Some("/films/Sour Secret.srt".to_owned()),
            ..Default::default()
        };
        let chapter = ChapterInfo {
            name: Some("The Butler Did It".to_owned()),
            ..ChapterInfo::default()
        };
        let shown = BaseItemDto {
            name: Some("Sour Secret".to_owned()),
            path: Some("/films/Sour Secret.mkv".to_owned()),
            media_streams: Some(vec![stream]),
            media_sources: Some(vec![MediaSourceInfo {
                name: Some("Sour Secret".to_owned()),
                chapters: vec![chapter.clone()],
                ..MediaSourceInfo::default()
            }]),
            remote_trailers: Some(vec![ferrofin_model::entities_media::MediaUrl {
                name: Some("Sour Secret (trailer)".to_owned()),
                url: Some("https://example.org/v/1".to_owned()),
            }]),
            chapters: Some(vec![chapter]),
            people: Some(vec![BaseItemPerson {
                name: Some("Ada Actor".to_owned()),
                id: Uuid::nil(),
                role: None,
                type_: ferrofin_model::data::PersonKind::Actor,
                primary_image_tag: None,
                image_blur_hashes: None,
            }]),
            ..BaseItemDto::default()
        };
        let nothing = HiddenDetails::default;
        let hide = |hidden| {
            let mut dto = shown.clone();
            crate::page_rules::hide_details(&mut dto, &row, hidden);
            dto
        };
        assert_eq!(hide(nothing()), shown);

        let cast = hide(HiddenDetails {
            cast: true,
            ..nothing()
        });
        assert_eq!(cast.people.as_deref(), Some(&[][..]));
        let with_cast = BaseItemDto {
            people: shown.people.clone(),
            ..cast
        };
        assert_eq!(with_cast, shown, "and nothing else");

        let chapters = hide(HiddenDetails {
            chapters: true,
            ..nothing()
        });
        let of_source = &chapters.media_sources.as_ref().unwrap()[0].chapters;
        for chapters in [chapters.chapters.as_ref().unwrap(), of_source] {
            assert_eq!(chapters[0].name.as_deref(), Some("Chapter 1"));
        }
        assert_eq!(chapters.name, shown.name);
        assert_eq!(chapters.people, shown.people);

        let title = hide(HiddenDetails {
            title: true,
            ..nothing()
        });
        assert_eq!(title.path, None);
        assert_eq!(title.media_streams.unwrap()[0].path, None);
        let source = &title.media_sources.unwrap()[0];
        assert_eq!(source.name.as_deref(), Some("Version 1"));
        let trailer = &title.remote_trailers.unwrap()[0];
        assert_eq!(trailer.name.as_deref(), Some("Trailer"));
        assert_eq!(trailer.url, shown.remote_trailers.as_ref().unwrap()[0].url);
        assert_eq!(title.chapters, shown.chapters);
        assert_eq!(title.people, shown.people);
    }

    /// Every picture in a hidden episode's response is marked, with the vague
    /// preview a client shows while it loads, except those of its series.
    #[test]
    fn the_pictures_of_a_hidden_item_are_marked_but_not_its_series() {
        use ferrofin_traits::page_rules::is_hidden_image;
        let [series, season] = [1, 2].map(Uuid::from_u128);
        let row = BaseItemEntity {
            series_id: Some(series.to_string().to_uppercase()),
            season_id: Some(season.to_string().to_uppercase()),
            type_: BaseItemKind::Episode.stored_type_name().unwrap().to_owned(),
            ..BaseItemEntity::default()
        };
        let tag = |tag: &str| Some(tag.to_owned());
        let hashes = |tags: &[&str]| -> HashMap<String, String> {
            let hash = |tag: &&str| ((*tag).to_owned(), format!("hash of {tag}"));
            tags.iter().map(hash).collect()
        };
        let shown = BaseItemDto {
            image_tags: Some(HashMap::from([
                (ImageType::Primary, "own".to_owned()),
                (ImageType::Logo, "logo".to_owned()),
            ])),
            backdrop_image_tags: Some(vec!["back1".to_owned(), "back2".to_owned()]),
            parent_primary_image_item_id: Some(season),
            parent_primary_image_tag: tag("season"),
            series_primary_image_tag: tag("series"),
            parent_thumb_item_id: Some(series),
            parent_thumb_image_tag: tag("series-thumb"),
            parent_backdrop_item_id: Some(season),
            parent_backdrop_image_tags: Some(vec!["behind-season".to_owned()]),
            image_blur_hashes: Some(HashMap::from([
                (ImageType::Primary, hashes(&["own", "season", "series"])),
                (ImageType::Thumb, hashes(&["series-thumb"])),
            ])),
            chapters: Some(vec![ChapterInfo {
                image_tag: tag("chapter"),
                ..ChapterInfo::default()
            }]),
            trickplay: Some([("1".to_owned(), HashMap::new())].into()),
            ..BaseItemDto::default()
        };
        let hide = |hidden| {
            let mut dto = shown.clone();
            crate::page_rules::hide_details(&mut dto, &row, hidden);
            dto
        };
        let all_but = HiddenDetails {
            images: false,
            title: true,
            ..HiddenDetails::default()
        };
        let pictures = |dto: &BaseItemDto| {
            let tags = dto.image_tags.clone().unwrap();
            let chapter = dto.chapters.as_ref().unwrap()[0].image_tag.clone();
            let mut tags: Vec<String> = tags.into_values().chain(chapter).collect();
            tags.extend(dto.backdrop_image_tags.clone().unwrap());
            tags.extend(dto.parent_backdrop_image_tags.clone().unwrap());
            tags.extend(dto.parent_primary_image_tag.clone());
            tags.sort();
            tags
        };
        let titled = hide(all_but);
        assert_eq!(pictures(&titled), pictures(&shown));
        assert_eq!(titled.trickplay, shown.trickplay);

        let hidden = hide(HiddenDetails {
            images: true,
            ..HiddenDetails::default()
        });
        let marked = pictures(&hidden);
        assert_eq!(marked.len(), 7);
        for (marked, shown) in marked.iter().zip(pictures(&shown)) {
            assert!(
                is_hidden_image(marked) && marked.starts_with(&shown),
                "{marked}"
            );
        }
        assert_eq!(
            hidden.series_primary_image_tag,
            shown.series_primary_image_tag
        );
        assert_eq!(hidden.parent_thumb_image_tag, shown.parent_thumb_image_tag);
        // A preview is found by the tag of its picture.
        let of = hidden.image_blur_hashes.as_ref().unwrap();
        let primary = &hidden.image_tags.as_ref().unwrap()[&ImageType::Primary];
        assert_eq!(of[&ImageType::Primary][primary], "hash of own");
        assert_eq!(of[&ImageType::Primary].len(), 3);
        assert_eq!(of[&ImageType::Primary]["series"], "hash of series");
        assert_eq!(of[&ImageType::Thumb], hashes(&["series-thumb"]));
        // The pictures of the seek bar are asked for without a tag.
        assert!(hidden.trickplay.unwrap().is_empty());
        assert_eq!(hidden.chapters.unwrap()[0].name, None);
    }

    /// An episode still being recorded is called by its series: its own title is
    /// beside that.
    #[test]
    fn a_recording_hides_its_own_title() {
        let row = BaseItemEntity {
            index_number: Some(3),
            type_: BaseItemKind::Episode.stored_type_name().unwrap().to_owned(),
            ..BaseItemEntity::default()
        };
        let title = HiddenDetails {
            title: true,
            ..HiddenDetails::default()
        };
        let recording = |name: &str, episode_title: &str, series: Option<&str>| {
            let mut dto = BaseItemDto {
                name: Some(name.to_owned()),
                episode_title: Some(episode_title.to_owned()),
                series_name: series.map(str::to_owned),
                ..BaseItemDto::default()
            };
            crate::page_rules::hide_details(&mut dto, &row, title);
            (dto.name.unwrap(), dto.episode_title.unwrap())
        };
        let number = || "Episode 3".to_owned();
        assert_eq!(
            recording("The Cold Ocean", "Sour Secret", Some("The Cold Ocean")),
            ("The Cold Ocean".to_owned(), number()),
        );
        // Not called by its series: the guide gave it a title beside its own.
        assert_eq!(recording("Sour", "Secret", None), (number(), number()));
    }

    /// The links of plugins are in the page only when it shows links, and only
    /// on the items with the id.
    #[tokio::test]
    async fn plugin_links_are_added_to_the_items_with_the_id() {
        struct Rules;
        #[async_trait]
        impl PageRuleStore for Rules {
            fn add_plugin(&self, _: Uuid, _: PageRules, _: ferrofin_traits::page_rules::IsRunning) {
            }
            fn set_item_links(&self, _: Uuid, _: Vec<ferrofin_traits::page_rules::ItemLink>) {}
            fn set_hidden_items(
                &self,
                _: Uuid,
                _: Uuid,
                _: ferrofin_traits::page_rules::HiddenItems,
            ) {
            }
            fn set_badges(&self, _: Uuid, _: ferrofin_traits::page_rules::BadgedItems) {}
            fn hidden_from_anyone(
                &self,
                _: &BaseItemEntity,
                _: Option<&BaseItemEntity>,
            ) -> HiddenDetails {
                HiddenDetails::default()
            }
            async fn in_effect(&self) -> Result<Vec<Arc<PageRules>>, ServiceError> {
                let link = ferrofin_traits::page_rules::ItemLink {
                    name: "Hello".to_owned(),
                    item_kinds: vec![BaseItemKind::Movie],
                    provider: "HelloDb".to_owned(),
                    template: "https://example.org/{id}".to_owned(),
                };
                Ok(vec![Arc::new(PageRules {
                    item_links: vec![link],
                    ..PageRules::default()
                })])
            }
        }
        let db = test_db().await;
        let (with, without) = (Uuid::new_v4(), Uuid::new_v4());
        for id in [with, without] {
            seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
            seed_provider_id(&db, id, "Imdb", "tt1375666").await;
        }
        seed_provider_id(&db, with, "HelloDb", "bbb-1").await;
        let items = [fetch_item(&db, with).await, fetch_item(&db, without).await];
        let svc = service(db).with_page_rules(Arc::new(Rules));
        let links = |dto: &BaseItemDto| -> Vec<String> {
            let urls = dto.external_urls.as_deref().unwrap();
            urls.iter().filter_map(|url| url.url.clone()).collect()
        };

        let page = svc
            .get_base_item_dtos(&items, &DtoOptions::default(), None, None, false)
            .await
            .unwrap();
        let imdb = "https://www.imdb.com/title/tt1375666";
        assert_eq!(links(&page[0]), ["https://example.org/bbb-1", imdb]);
        assert_eq!(links(&page[1]), [imdb]);

        let plain = DtoOptions {
            fields: Vec::new(),
            ..DtoOptions::default()
        };
        let page = svc
            .get_base_item_dtos(&items, &plain, None, None, false)
            .await
            .unwrap();
        assert!(page[0].external_urls.is_none());
    }

    #[tokio::test]
    async fn a_photos_exif_fields_come_back_out_of_the_data_blob() {
        // The scan writes the EXIF under Jellyfin's own property names; the DTO
        // reads them back so a client's photo detail page has them.
        let db = test_db().await;
        let id = Uuid::new_v4();
        let data = r#"{"CameraMake":"ACME","CameraModel":"X1","Software":"Darktable",
            "ExposureTime":0.008,"FocalLength":35.0,"Orientation":"RightTop",
            "Aperture":2.8,"ShutterSpeed":7.0,"Latitude":51.5,"Longitude":-0.12,
            "Altitude":11.0,"IsoSpeedRating":400}"#;
        seed_item_with_data(&db, id, BaseItemKind::Photo, "DSC_0001", data).await;

        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.camera_make.as_deref(), Some("ACME"));
        assert_eq!(dto.camera_model.as_deref(), Some("X1"));
        assert_eq!(dto.software.as_deref(), Some("Darktable"));
        assert_eq!(dto.exposure_time, Some(0.008));
        assert_eq!(dto.focal_length, Some(35.0));
        assert_eq!(dto.aperture, Some(2.8));
        assert_eq!(dto.shutter_speed, Some(7.0));
        assert_eq!(dto.latitude, Some(51.5));
        assert_eq!(dto.longitude, Some(-0.12));
        assert_eq!(dto.altitude, Some(11.0));
        assert_eq!(dto.iso_speed_rating, Some(400));
        assert_eq!(
            dto.image_orientation,
            Some(ferrofin_model::drawing::ImageOrientation::RightTop)
        );
    }

    #[tokio::test]
    async fn a_photo_carries_its_albums_name_and_id() {
        // C# `SetPhotoProperties` reads `Photo.AlbumEntity` and sets both
        // fields; jellyfin-web's photo viewer pages through an album by AlbumId.
        let db = test_db().await;
        let album = Uuid::new_v4();
        let photo = Uuid::new_v4();
        let loose = Uuid::new_v4();
        let folder = Uuid::new_v4();
        seed_folder_item(&db, album, BaseItemKind::PhotoAlbum, "Iceland 2024", None).await;
        seed_child_item(&db, photo, BaseItemKind::Photo, "DSC_0002", album).await;
        // A loose photo hangs off the library's collection folder, which is not
        // an album — neither field may be set for it.
        seed_folder_item(&db, folder, BaseItemKind::CollectionFolder, "Photos", None).await;
        seed_child_item(&db, loose, BaseItemKind::Photo, "DSC_0003", folder).await;

        let svc = service(db.clone());
        let dto = svc
            .get_base_item_dto(
                &fetch_item(&db, photo).await,
                &DtoOptions::default(),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(dto.album.as_deref(), Some("Iceland 2024"));
        assert_eq!(dto.album_id, Some(album));

        let dto = svc
            .get_base_item_dto(
                &fetch_item(&db, loose).await,
                &DtoOptions::default(),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(dto.album, None);
        assert_eq!(dto.album_id, None);
    }

    #[tokio::test]
    async fn a_movie_never_grows_photo_fields() {
        // The EXIF keys only mean anything on a Photo; a movie whose Data blob
        // happens to carry one must not sprout a camera on its detail page.
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_item_with_data(
            &db,
            id,
            BaseItemKind::Movie,
            "M",
            r#"{"CameraMake":"ACME"}"#,
        )
        .await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(dto.camera_make, None);
    }

    #[tokio::test]
    async fn a_repeated_item_on_one_page_keeps_its_prefetched_rows() {
        // A page may legitimately list the same item twice — a playlist
        // repeating a track, or `/Items?ids=` handed the same id twice. The
        // prefetched relation maps are read once per OCCURRENCE, so the
        // page-build must not hand the first occurrence the only copy and
        // leave the second one bare (`take_or_clone`'s `repeated` guard).
        // All four maps `take_or_clone` drains are covered — images, user_data,
        // provider_ids, chapters — because the whole risk of the change is
        // "was the right flag threaded to each site", and each site must be
        // caught individually. Against an EMPTY map `.remove()` and
        // `.get().cloned()` are indistinguishable, so every map here is
        // deliberately populated (the fakes return non-empty trickplay/streams).
        // The trickplay rows are keyed by media source and shared, never
        // drained; the second occurrence must still get its manifest.
        let db = test_db().await;
        let id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        seed_named_item(&db, id, BaseItemKind::Movie, "Twice").await;
        seed_images(
            &db,
            id,
            &[image_info(ImageType::Primary, "/primary.jpg", Some("LKO2"))],
        )
        .await;
        seed_provider_id(&db, id, "Imdb", "tt1375666").await;
        let item = fetch_item(&db, id).await;
        // Backs the chapter repository, so `chapters` is a populated map.
        let svc = service_with_chapters(db);
        let options = DtoOptions {
            fields: vec![
                ItemFields::ProviderIds,
                ItemFields::Chapters,
                ItemFields::Trickplay,
                // Without MediaSources, `media_streams` is read only by the
                // MediaStreams field, and a repeated id is read again by its
                // next occurrence — so that half of the guard is covered here.
                ItemFields::MediaStreams,
            ],
            ..DtoOptions::default()
        };

        let dtos = svc
            .get_base_item_dtos(
                &[item.clone(), item.clone()],
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();

        assert_eq!(dtos.len(), 2);
        for (i, dto) in dtos.iter().enumerate() {
            let tags = dto
                .image_tags
                .as_ref()
                .unwrap_or_else(|| panic!("occurrence {i} lost its image tags"));
            assert_eq!(
                tags[&ImageType::Primary],
                "tag:/primary.jpg",
                "occurrence {i} lost its primary image"
            );
            let hashes = dto
                .image_blur_hashes
                .as_ref()
                .unwrap_or_else(|| panic!("occurrence {i} lost its blur hashes"));
            assert_eq!(hashes[&ImageType::Primary]["tag:/primary.jpg"], "LKO2");
            assert_eq!(
                dto.provider_ids
                    .as_ref()
                    .unwrap_or_else(|| panic!("occurrence {i} lost its provider ids"))["Imdb"],
                "tt1375666",
                "occurrence {i} lost its provider ids"
            );
            assert!(dto.user_data.is_some(), "occurrence {i} lost its user data");
            assert!(
                !dto.chapters
                    .as_ref()
                    .unwrap_or_else(|| panic!("occurrence {i} lost its chapters"))
                    .is_empty(),
                "occurrence {i} got an empty chapter list"
            );
            assert!(
                !dto.trickplay
                    .as_ref()
                    .unwrap_or_else(|| panic!("occurrence {i} lost its trickplay manifest"))
                    .is_empty(),
                "occurrence {i} got an empty trickplay manifest"
            );
            assert!(
                dto.media_streams.as_ref().is_some_and(|s| !s.is_empty()),
                "occurrence {i} lost its media streams"
            );
        }
        // Both projections are identical — the second is not a degraded copy.
        assert_eq!(dtos[0].image_tags, dtos[1].image_tags);
        assert_eq!(dtos[0].provider_ids, dtos[1].provider_ids);
        assert_eq!(dtos[0].chapters, dtos[1].chapters);
        assert_eq!(dtos[0].user_data, dtos[1].user_data);
        assert_eq!(dtos[0].trickplay, dtos[1].trickplay);
    }

    #[tokio::test]
    async fn a_video_requesting_both_media_sources_and_streams_gets_both() {
        // Item detail asks for MediaSources AND MediaStreams. The MediaSources
        // block moves the item's prefetched streams into its own source, so
        // the MediaStreams field must read that source: reading the map after
        // the move would silently empty `MediaStreams` on every `/Items/{id}` —
        // killing audio/subtitle track selection in every client — and no other
        // test notices. This pins that ordering.
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Streamed").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources, ItemFields::MediaStreams],
            ..DtoOptions::default()
        };

        let dtos = svc
            .get_base_item_dtos(&[item], &options, None, None, false)
            .await
            .unwrap();

        let dto = &dtos[0];
        let sources = dto.media_sources.as_ref().expect("MediaSources requested");
        assert!(
            !sources[0].media_streams.is_empty(),
            "MediaSources lost its streams"
        );
        assert!(
            dto.media_streams.as_ref().is_some_and(|s| !s.is_empty()),
            "MediaStreams emptied — the second read of the prefetched map lost its rows"
        );
    }

    /// `dto.MediaStreams = mediaStreams` runs for every `IHasMediaSources`
    /// item, empty or not (v12.4 `DtoService.cs:1467-1494`): a video with no
    /// stream rows (a file ffprobe could not read) carries `[]`, whether the
    /// streams come off its own source or straight from the rows.
    #[tokio::test]
    async fn a_video_with_no_streams_gets_an_empty_media_streams_list() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Broken Reel").await;
        let item = fetch_item(&db, id).await;
        let svc = service_with_sources(
            db,
            FakeSources {
                streams: Some(Vec::new()),
                ..FakeSources::default()
            },
        );

        for fields in [
            vec![ItemFields::MediaStreams],
            vec![ItemFields::MediaSources, ItemFields::MediaStreams],
        ] {
            let options = DtoOptions {
                fields: fields.clone(),
                ..DtoOptions::default()
            };
            let dto = svc
                .get_base_item_dto(&item, &options, None, None)
                .await
                .unwrap();
            assert_eq!(dto.media_streams, Some(Vec::new()), "fields {fields:?}");
        }
    }

    /// A kind that is not `IHasMediaSources` upstream (a `Book`) never gets
    /// `MediaStreams`, even when it owns stream rows.
    #[tokio::test]
    async fn a_book_with_stream_rows_gets_no_media_streams() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Book, "Read Me").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::MediaStreams],
            ..DtoOptions::default()
        };

        let dto = svc
            .get_base_item_dto(&item, &options, None, None)
            .await
            .unwrap();

        assert_eq!(dto.media_streams, None);
    }

    /// `dto.OriginalTitle = item.OriginalTitle` only under
    /// `ItemFields.OriginalTitle` (v12.4 `DtoService.cs:1230-1233`), unlike
    /// the `Name` and `OfficialRating` beside it.
    #[tokio::test]
    async fn original_title_needs_its_field() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "Spirited Away").await;
        let mut item = fetch_item(&db, id).await;
        item.original_title = Some("Sen to Chihiro".to_owned());
        let svc = service(db);

        let bare = DtoOptions {
            fields: Vec::new(),
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&item, &bare, None, None)
            .await
            .unwrap();
        assert_eq!(dto.name.as_deref(), Some("Spirited Away"));
        assert_eq!(dto.original_title, None);

        let asked = DtoOptions {
            fields: vec![ItemFields::OriginalTitle],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&item, &asked, None, None)
            .await
            .unwrap();
        assert_eq!(dto.original_title.as_deref(), Some("Sen to Chihiro"));
    }

    /// The item DTO's sources run `GetStaticMediaSources(item, true, user)`'s
    /// per-user tail (v12.2 `DtoService.cs:410` → `MediaSourceManager.cs:
    /// 397-421`), from page-wide reads: an episode with no original language
    /// of its own takes its series' for an `OriginalLanguage` audio
    /// preference, the subtitle the user remembers wins, and the user's
    /// policy sets the `Supports*` flags. Without a user the sources stay as
    /// built.
    #[tokio::test]
    async fn media_sources_carry_the_users_default_streams_and_permissions() {
        use ferrofin_db::enums::PermissionKind;
        use ferrofin_model::entities::MediaStreamType::{Audio, Subtitle, Video};

        let db = test_db().await;
        let series = Uuid::new_v4();
        let episode = Uuid::new_v4();
        seed_folder_item(&db, series, BaseItemKind::Series, "Show", None).await;
        let mut row = fetch_item(&db, series).await;
        row.original_language = Some("fra".to_owned());
        save_item(&db, &row).await;
        seed_item_of_series(&db, episode, BaseItemKind::Episode, "Pilot", series).await;
        let mut row = fetch_item(&db, episode).await;
        row.media_type = Some("Video".to_owned());
        save_item(&db, &row).await;
        let item = fetch_item(&db, episode).await;

        let user_id = Uuid::new_v4();
        let mut user = seed_user(&db, user_id).await;
        user.audio_language_preference = Some("OriginalLanguage".to_owned());
        user.play_default_audio_track = false;
        user.remember_subtitle_selections = true;
        crate::user_data_manager::seed_content_permissions(
            &db,
            user_id,
            &[
                PermissionKind::EnableAudioPlaybackTranscoding,
                PermissionKind::EnablePlaybackRemuxing,
            ],
            &[],
        )
        .await;
        crate::test_support::seed_user_data(&db, user_id, episode, false, None).await;
        crate::user_data_manager::remember_streams(&db, user_id, episode, None, Some(4)).await;

        let stream = |index, stream_type, language: &str, is_default| MediaStream {
            index,
            stream_type,
            language: Some(language.to_owned()),
            is_default,
            ..MediaStream::default()
        };
        let (mut svc, _tmp) = service_with_real_permissions(&db).await;
        svc.media_sources = Arc::new(FakeSources {
            no_alternates: true,
            streams: Some(vec![
                stream(0, Video, "und", true),
                stream(1, Audio, "eng", true),
                stream(2, Audio, "fra", false),
                stream(3, Subtitle, "eng", true),
                stream(4, Subtitle, "fra", false),
            ]),
            ..FakeSources::default()
        });
        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources, ItemFields::MediaStreams],
            ..DtoOptions::default()
        };

        let single = svc
            .get_base_item_dto(&item, &options, Some(&user), None)
            .await
            .expect("dto");
        let page = svc
            .get_base_item_dtos(
                std::slice::from_ref(&item),
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .expect("page");
        for dto in [&single, &page[0]] {
            let source = &dto.media_sources.as_ref().expect("sources")[0];
            assert_eq!(source.default_audio_stream_index, Some(2), "series' French");
            assert_eq!(source.default_subtitle_stream_index, Some(4), "remembered");
            assert!(
                !source.supports_transcoding,
                "no video transcoding permission"
            );
            assert!(source.supports_direct_stream, "remuxing permitted");
            assert_eq!(
                dto.media_streams.as_ref(),
                Some(&source.media_streams),
                "MediaStreams are the item's own source's, scores included"
            );
        }

        let anonymous = svc
            .get_base_item_dto(&item, &options, None, None)
            .await
            .expect("dto");
        let source = &anonymous.media_sources.as_ref().expect("sources")[0];
        assert_eq!(source.default_subtitle_stream_index, None);
        assert!(source.supports_transcoding, "as built");
    }

    /// A Live TV channel is `IHasMediaSources` too, so its placeholder source
    /// gets the same per-user policy flags (`MediaSourceManager.cs:409-417`):
    /// a television channel by video transcoding and remuxing, a radio
    /// channel (`MediaType` Audio) by audio transcoding. Without a user it
    /// stays as built.
    #[tokio::test]
    async fn a_channels_source_carries_the_users_permissions() {
        use ferrofin_db::enums::PermissionKind;

        let db = test_db().await;
        let (tv, radio) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, name, media_type) in [(tv, "News", "Video"), (radio, "Jazz", "Audio")] {
            seed_named_item(&db, id, BaseItemKind::LiveTvChannel, name).await;
            let mut row = fetch_item(&db, id).await;
            row.media_type = Some(media_type.to_owned());
            save_item(&db, &row).await;
        }
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        crate::user_data_manager::seed_content_permissions(
            &db,
            user_id,
            &[PermissionKind::EnableAudioPlaybackTranscoding],
            &[],
        )
        .await;
        let (svc, _tmp) = service_with_real_permissions(&db).await;
        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        let channels = [fetch_item(&db, tv).await, fetch_item(&db, radio).await];
        let flags = |dto: &BaseItemDto| {
            let source = &dto.media_sources.as_ref().expect("sources")[0];
            (source.supports_transcoding, source.supports_direct_stream)
        };

        let page = svc
            .get_base_item_dtos(&channels, &options, Some(&user), None, true)
            .await
            .expect("page");
        let single = svc
            .get_base_item_dto(&channels[0], &options, Some(&user), None)
            .await
            .expect("dto");
        assert_eq!(flags(&page[0]), (false, false), "television channel");
        assert_eq!(flags(&single), (false, false), "television channel, alone");
        assert_eq!(flags(&page[1]), (true, true), "radio channel");

        let anonymous = svc
            .get_base_item_dto(&channels[0], &options, None, None)
            .await
            .expect("dto");
        assert_eq!(flags(&anonymous), (true, true), "as built");
    }

    #[tokio::test]
    async fn an_items_alternate_version_keeps_its_streams_when_also_on_the_page() {
        // The other half of the `media_streams` exclusion: the map is read once
        // more keyed by a merged ALTERNATE's id, so draining it at EITHER
        // per-item read site strands the alternate. A single-item page can't
        // show this (a drain still returns the value to its own reader), so the
        // page here deliberately overlaps — `FakeSources` hands every primary
        // the same canned alternate id, which is also the first item's own id.
        let db = test_db().await;
        let shared = Uuid::from_u128(0xA17);
        let other = Uuid::from_u128(0xA16);
        seed_named_item(&db, shared, BaseItemKind::Movie, "Alt Cut").await;
        seed_named_item(&db, other, BaseItemKind::Movie, "Feature").await;
        let a = fetch_item(&db, shared).await;
        let b = fetch_item(&db, other).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources, ItemFields::MediaStreams],
            ..DtoOptions::default()
        };

        let dtos = svc
            .get_base_item_dtos(&[a, b], &options, None, None, false)
            .await
            .unwrap();

        for (i, dto) in dtos.iter().enumerate() {
            let sources = dto.media_sources.as_ref().expect("MediaSources requested");
            for (j, source) in sources.iter().enumerate() {
                assert!(
                    !source.media_streams.is_empty(),
                    "item {i} source {j} lost its streams — a prefetched \
                     media_streams entry was drained out from under it"
                );
            }
        }
    }

    /// One page holding every way an id's prefetched streams and attachments
    /// are read more than once, and one item that nothing reads again:
    /// `lone` has no versions; `primary` has a merged version `cut` that is
    /// not on the page; `twice` is listed twice; `holder` lists `listed` as
    /// its version and both are on the page, so each one's sources read the
    /// other's rows. `cut` and `listed` have no subtitle stream, so a source
    /// handed another id's streams shows.
    struct VersionsPage {
        svc: FerrofinDtoService,
        rows: Vec<BaseItemEntity>,
        lone: Uuid,
        primary: Uuid,
        cut: Uuid,
        twice: Uuid,
        holder: Uuid,
        listed: Uuid,
    }

    async fn versions_page() -> VersionsPage {
        let db = test_db().await;
        let [lone, primary, cut, twice, holder, listed] =
            [0xB01, 0xB02, 0xB03, 0xB04, 0xB05, 0xB06].map(Uuid::from_u128);
        for (id, name) in [
            (lone, "Lone"),
            (primary, "Primary"),
            (cut, "Primary Cut"),
            (twice, "Twice"),
            (holder, "Holder"),
            (listed, "Holder Cut"),
        ] {
            seed_named_item(&db, id, BaseItemKind::Movie, name).await;
        }
        link_alternate_version(&db, cut, primary).await;
        link_alternate_version(&db, listed, holder).await;
        let mut rows = Vec::new();
        for id in [lone, primary, twice, holder, twice, listed] {
            rows.push(fetch_item(&db, id).await);
        }
        let svc = service_with_sources(
            db.clone(),
            FakeSources {
                stored_alternates: Some(db),
                without_subtitles: [cut, listed].into_iter().collect(),
                ..FakeSources::default()
            },
        );
        VersionsPage {
            svc,
            rows,
            lone,
            primary,
            cut,
            twice,
            holder,
            listed,
        }
    }

    fn sources_and_streams() -> DtoOptions {
        DtoOptions {
            fields: vec![ItemFields::MediaSources, ItemFields::MediaStreams],
            ..DtoOptions::default()
        }
    }

    /// The `MediaSources` block moves an item's own prefetched streams and
    /// attachments into its source when nothing on the page reads them
    /// again — the `MediaStreams` field then reads that source, not the map —
    /// and copies them otherwise: a version's rows (every page item whose
    /// group reaches it reads them), a repeated item's (its next occurrence),
    /// and the rows of an item another page item lists as its version or
    /// primary. Moving any of those would strand a later reader.
    #[tokio::test]
    async fn media_sources_move_only_the_rows_no_later_reader_needs() {
        let page = versions_page().await;
        let options = sources_and_streams();
        let page_reads = page
            .svc
            .prefetch(&page.rows, &options, None, None, RowRead::List, 1);
        let mut prefetched = Box::pin(page_reads).await.unwrap();
        for item in &page.rows {
            let id = row_id(item);
            let repeated = id == page.twice;
            page.svc
                .build_dto(item, &options, None, None, &mut prefetched, repeated)
                .await
                .unwrap();
        }

        for moved in [page.lone, page.primary] {
            assert!(
                !prefetched.media_streams.contains_key(&moved),
                "{moved}'s streams were copied, not moved"
            );
            assert!(
                !prefetched.media_attachments.contains_key(&moved),
                "{moved}'s attachments were copied, not moved"
            );
        }
        for kept in [page.cut, page.twice, page.holder, page.listed] {
            assert!(
                prefetched.media_streams.contains_key(&kept),
                "{kept}'s streams were moved out from under a later reader"
            );
            assert!(
                prefetched.media_attachments.contains_key(&kept),
                "{kept}'s attachments were moved out from under a later reader"
            );
        }
    }

    /// Every source on that page carries its own id's streams and
    /// attachments, the `MediaStreams` field is the item's own source's, and
    /// both occurrences of the repeated item are the same DTO.
    #[tokio::test]
    async fn every_source_on_a_page_of_versions_and_repeats_has_its_own_rows() {
        let page = versions_page().await;

        let dtos = page
            .svc
            .get_base_item_dtos(&page.rows, &sources_and_streams(), None, None, false)
            .await
            .unwrap();

        let groups = [
            (page.lone, vec![page.lone]),
            (page.primary, vec![page.primary, page.cut]),
            (page.twice, vec![page.twice]),
            (page.holder, vec![page.holder, page.listed]),
            (page.twice, vec![page.twice]),
            (page.listed, vec![page.listed, page.holder]),
        ];
        assert_eq!(dtos.len(), groups.len());
        for (dto, (id, group)) in dtos.iter().zip(groups) {
            assert_eq!(dto.id, id);
            let sources = dto.media_sources.as_ref().expect("MediaSources requested");
            let mut source_ids: Vec<String> = sources.iter().filter_map(|s| s.id.clone()).collect();
            source_ids.sort();
            let mut expected: Vec<String> = group.iter().map(|g| g.simple().to_string()).collect();
            expected.sort();
            assert_eq!(source_ids, expected, "{id}'s sources");
            for source in sources {
                let source_id = source.id.as_deref().expect("source id");
                let subtitled = ![page.cut, page.listed]
                    .iter()
                    .any(|v| v.simple().to_string() == source_id);
                assert_eq!(
                    source.media_streams.len(),
                    if subtitled { 2 } else { 1 },
                    "{id}'s source {source_id} carries another id's streams"
                );
                assert_eq!(
                    source
                        .media_attachments
                        .iter()
                        .map(|a| a.file_name.clone())
                        .collect::<Vec<_>>(),
                    vec![Some(format!("{source_id}.ttf"))],
                    "{id}'s source {source_id} carries another id's attachments"
                );
            }
            let own = id.simple().to_string();
            let own_source = sources
                .iter()
                .find(|s| s.id.as_deref() == Some(own.as_str()))
                .expect("the item's own source");
            assert_eq!(
                dto.media_streams.as_ref(),
                Some(&own_source.media_streams),
                "{id}'s MediaStreams are its own source's"
            );
        }
        assert_eq!(
            serde_json::to_value(&dtos[2]).unwrap(),
            serde_json::to_value(&dtos[4]).unwrap(),
            "the repeated item's second occurrence is the same DTO"
        );
    }

    #[tokio::test]
    async fn resolves_images_into_tags_and_blurhashes() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        // Primary (single) + backdrop (multiple) images, one with a blurhash.
        seed_images(
            &db,
            id,
            &[
                image_info(ImageType::Primary, "/primary.jpg", Some("LKO2")),
                image_info(ImageType::Screenshot, "/screenshot.png", Some("SHOT")),
                image_info(ImageType::Backdrop, "/backdrop.jpg", None),
            ],
        )
        .await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        let image_tags = dto.image_tags.as_ref().expect("image tags");
        assert_eq!(image_tags[&ImageType::Primary], "tag:/primary.jpg");
        assert_eq!(image_tags[&ImageType::Screenshot], "tag:/screenshot.png");
        assert_eq!(
            dto.backdrop_image_tags.as_deref(),
            Some(&["tag:/backdrop.jpg".to_owned()][..])
        );
        // Blurhash recorded under the primary image's tag.
        let hashes = dto.image_blur_hashes.as_ref().expect("blur hashes");
        assert_eq!(hashes[&ImageType::Primary]["tag:/primary.jpg"], "LKO2");
        assert_eq!(
            hashes[&ImageType::Screenshot]["tag:/screenshot.png"],
            "SHOT"
        );
        // Aspect ratio comes from the fake processor's 400x200 → 2.0.
        assert_eq!(dto.primary_image_aspect_ratio, Some(2.0));
    }

    #[tokio::test]
    async fn image_tags_is_empty_map_not_null_when_item_has_no_images() {
        // An item with no images must still serialize `ImageTags` as `{}` (not
        // omit it → null). The Jellyfin Android TV client NPEs on
        // `getImageTags().containsKey(...)` when it is null. Matches Jellyfin's
        // `dto.ImageTags = []` inside `EnableImages`.
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        let image_tags = dto.image_tags.as_ref().expect("ImageTags must be present");
        assert!(
            image_tags.is_empty(),
            "empty map for an item with no images"
        );
        // Same rule for ImageBlurHashes: Jellyfin always emits `{}`, never null.
        let hashes = dto
            .image_blur_hashes
            .as_ref()
            .expect("ImageBlurHashes must be present");
        assert!(hashes.is_empty(), "empty blurhash map, not null");
    }

    #[tokio::test]
    async fn attaches_user_data_when_a_user_is_present() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), Some(&user), None)
            .await
            .unwrap();

        assert!(dto.user_data.as_ref().expect("user data").is_favorite);
    }

    #[tokio::test]
    async fn item_by_name_counts_use_the_count_service() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Genre, "Action").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.movie_count, Some(3));
        assert_eq!(dto.series_count, Some(2));
        // Child count sums the per-kind counts.
        assert_eq!(dto.child_count, Some(5));
    }

    #[tokio::test]
    async fn child_count_attaches_to_folders_when_requested() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_folder_item(&db, id, BaseItemKind::Season, "Season 1", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::ChildCount],
            ..DtoOptions::default()
        };

        // Both the single and the batch path attach the count-service value.
        let dto = svc
            .get_base_item_dto(&item, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.child_count, Some(4));
        let dtos = svc
            .get_base_item_dtos(
                std::slice::from_ref(&item),
                &options,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(dtos[0].child_count, Some(4));

        // C# attaches ChildCount in `AttachUserSpecificInfo`: no user → no count.
        let anon = svc
            .get_base_item_dto(&item, &options, None, None)
            .await
            .unwrap();
        assert_eq!(anon.child_count, None);
        // And only when the field is requested (default options enable every
        // field, so pass an explicitly empty list).
        let no_fields = DtoOptions {
            fields: vec![],
            ..DtoOptions::default()
        };
        let no_field = svc
            .get_base_item_dto(&item, &no_fields, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(no_field.child_count, None);
    }

    /// The `folder.LinkedChildren.Length` half of upstream's ChildCount
    /// shortcut (v10.11.8 Emby.Server.Implementations/Dto/DtoService.cs:481-486).
    ///
    /// It runs with NO `ItemFields` gate, so a playlist page that asked for
    /// neither `ChildCount` nor `RecursiveItemCount` still carries a count on
    /// 10.11.8 — a playlist's entries ARE its linked children. Ferrofin ported
    /// only `dto.ChildCount = dto.RecursiveItemCount;` and answered with no
    /// `ChildCount` at all on exactly that page.
    #[tokio::test]
    async fn child_count_falls_back_to_the_linked_children_length() {
        let db = test_db().await;
        let playlist = Uuid::new_v4();
        let season = Uuid::new_v4();
        seed_folder_item(&db, playlist, BaseItemKind::Playlist, "Road Trip", None).await;
        seed_folder_item(&db, season, BaseItemKind::Season, "Season 1", None).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let playlist_row = fetch_item(&db, playlist).await;
        let season_row = fetch_item(&db, season).await;
        // Neither ChildCount nor RecursiveItemCount requested: the ONLY thing
        // that can answer is the linked-children length.
        let no_fields = DtoOptions {
            fields: vec![],
            ..DtoOptions::default()
        };

        let svc = service_with_linked_children(db.clone(), 7);
        let dto = svc
            .get_base_item_dto(&playlist_row, &no_fields, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            Some(7),
            dto.child_count,
            "a playlist reports its linked-children length"
        );
        // The batch path too — the prefetch is where the count comes from.
        let dtos = svc
            .get_base_item_dtos(
                std::slice::from_ref(&playlist_row),
                &no_fields,
                Some(&user),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(Some(7), dtos[0].child_count);

        // `AttachUserSpecificInfo` runs only for a user.
        let anon = svc
            .get_base_item_dto(&playlist_row, &no_fields, None, None)
            .await
            .unwrap();
        assert_eq!(None, anon.child_count);

        // `if (folderChildCount > 0)`: an empty LinkedChildren array — what a
        // real MusicAlbum and Season have — leaves ChildCount unset rather than
        // reporting a spurious 0.
        let empty = service_with_linked_children(db, 0);
        for row in [&season_row, &playlist_row] {
            assert_eq!(
                None,
                empty
                    .get_base_item_dto(row, &no_fields, Some(&user), None)
                    .await
                    .unwrap()
                    .child_count
            );
        }
    }

    /// A library of `collection_type` (`None`: untyped).
    async fn seed_library(db: &Database, collection_type: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        let data = collection_type.map_or_else(
            || "{}".to_owned(),
            |kind| format!(r#"{{"CollectionType":"{kind}"}}"#),
        );
        seed_folder_with_data(
            db,
            id,
            BaseItemKind::CollectionFolder,
            "Library",
            &data,
            None,
        )
        .await;
        id
    }

    /// [`service`] over a library that reads the database and a count
    /// service that records what it is asked.
    fn child_count_service(db: Database, counts: FakeCounts) -> FerrofinDtoService {
        FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(DbBackedLibrary { db }),
            Arc::new(FakeUserData),
            Arc::new(counts),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        )
    }

    fn child_count_options() -> DtoOptions {
        DtoOptions {
            fields: vec![ItemFields::ChildCount],
            ..DtoOptions::default()
        }
    }

    /// v12.2 `GetChildCountSourceIds`: a library counts its own children (the
    /// real count batch counts its physical folders), where 12.0 returned a
    /// random 1..10.
    #[tokio::test]
    async fn a_library_counts_its_children() {
        let db = test_db().await;
        let library = seed_library(&db, Some("tvshows")).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let item = fetch_item(&db, library).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        assert_eq!(*asks.lock().expect("asks"), [library]);
        assert_eq!(dto.child_count, Some(4));
    }

    /// Upstream `DtoServiceTests.GetBaseItemDtos_NoUser_SkipsTheChildCountBatch`:
    /// a child count is attached only to a user's DTO, so with no user the batch
    /// never runs.
    #[tokio::test]
    async fn without_a_user_the_child_count_batch_never_runs() {
        let db = test_db().await;
        let library = seed_library(&db, Some("movies")).await;
        let item = fetch_item(&db, library).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.child_count, None);
        assert!(asks.lock().expect("asks").is_empty());
    }

    /// Upstream `DtoServiceTests.GetBaseItemDtos_GroupedMoviesView_CountsEveryLibraryGroupedIntoIt`:
    /// a grouped `movies` view has no library of its own, so it sums the
    /// libraries the user grouped into it, an untyped one included. A grouped
    /// tvshows library and an ungrouped movies library are not counted. Upstream
    /// asks for each library's two physical folders (4 each, 16); the real
    /// count batch here translates a library to its physical folders itself, so
    /// the libraries are what it is asked for (4 each, 8).
    #[tokio::test]
    async fn a_grouped_movies_view_counts_every_library_grouped_into_it() {
        let db = test_db().await;
        let grouped = seed_library(&db, Some("movies")).await;
        let untyped = seed_library(&db, None).await;
        let shows = seed_library(&db, Some("tvshows")).await;
        let _ungrouped = seed_library(&db, Some("movies")).await;
        let user_id = Uuid::new_v4();
        let user = crate::test_support::seed_user_with_defaults(&db, user_id).await;
        let values: Vec<String> = [grouped, untyped, shows]
            .iter()
            .map(ToString::to_string)
            .collect();
        crate::user_entity_ext::set_preference(
            &db,
            &guid_to_db(user_id),
            ferrofin_db::enums::PreferenceKind::GroupedFolders,
            &values,
        )
        .await
        .expect("group the folders");
        let view = Uuid::new_v4();
        seed_folder_with_data(
            &db,
            view,
            BaseItemKind::UserView,
            "Movies",
            r#"{"ViewType":"movies"}"#,
            None,
        )
        .await;
        let item = fetch_item(&db, view).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        let mut expected = vec![grouped, untyped];
        expected.sort_unstable();
        assert_eq!(*asks.lock().expect("asks"), expected);
        assert_eq!(dto.child_count, Some(8));
    }

    /// `UserView.GetChildCount` is `GetChildren(user, true).Count`, which runs
    /// the view's builder: a view with no count source over a folder (the
    /// default builder) counts that folder's children, not its own (none).
    #[tokio::test]
    async fn a_view_with_no_count_source_counts_what_its_builder_lists() {
        let db = test_db().await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let folder = Uuid::new_v4();
        seed_folder_item(&db, folder, BaseItemKind::Folder, "Shown", None).await;
        for name in ["One", "Two"] {
            crate::test_support::seed_child_item(
                &db,
                Uuid::new_v4(),
                BaseItemKind::Movie,
                name,
                folder,
            )
            .await;
        }
        let view = Uuid::new_v4();
        seed_folder_with_data(
            &db,
            view,
            BaseItemKind::UserView,
            "Shown",
            &format!(r#"{{"DisplayParentId":"{folder}"}}"#),
            None,
        )
        .await;
        let item = fetch_item(&db, view).await;
        let svc = service_with(
            db.clone(),
            Arc::new(crate::test_support::concrete_library_manager_over(db)),
        );

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        assert_eq!(dto.child_count, Some(2));
    }

    /// Upstream `DtoServiceTests.GetBaseItemDtos_SubViewOfALibrary_DoesNotCountTheLibrary`:
    /// a sub-view such as "Continue Watching" hangs off the library its view
    /// was built over, but it holds a query, so it never counts the library. It
    /// counts its own browse instead (the fake's is empty).
    #[tokio::test]
    async fn a_sub_view_of_a_library_does_not_count_the_library() {
        let db = test_db().await;
        let library = seed_library(&db, Some("movies")).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let sub_view = Uuid::new_v4();
        seed_folder_with_data(
            &db,
            sub_view,
            BaseItemKind::UserView,
            "Continue Watching",
            &format!(r#"{{"ViewType":"movieresume","DisplayParentId":"{library}"}}"#),
            None,
        )
        .await;
        let item = fetch_item(&db, sub_view).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        assert!(asks.lock().expect("asks").is_empty());
        assert_eq!(dto.child_count, Some(0));
    }

    /// `GetChildCountSourceIds`'s parent guards: a `movies` view whose parent
    /// is another view, is missing, or is not a folder does not stand for it,
    /// and falls through to the libraries the user grouped.
    #[rstest::rstest]
    #[case::the_parent_is_a_view(Some(BaseItemKind::UserView))]
    #[case::the_parent_is_not_a_folder(Some(BaseItemKind::Movie))]
    #[case::the_parent_is_missing(None)]
    #[tokio::test]
    async fn a_movies_view_without_a_library_parent_counts_the_grouped_libraries(
        #[case] parent_kind: Option<BaseItemKind>,
    ) {
        let db = test_db().await;
        let grouped = seed_library(&db, Some("movies")).await;
        let user_id = Uuid::new_v4();
        let user = crate::test_support::seed_user_with_defaults(&db, user_id).await;
        crate::user_entity_ext::set_preference(
            &db,
            &guid_to_db(user_id),
            ferrofin_db::enums::PreferenceKind::GroupedFolders,
            &[grouped.to_string()],
        )
        .await
        .expect("group the folder");
        let parent = Uuid::new_v4();
        match parent_kind {
            Some(BaseItemKind::UserView) => {
                seed_folder_with_data(
                    &db,
                    parent,
                    BaseItemKind::UserView,
                    "Parent",
                    r#"{"ViewType":"movies"}"#,
                    None,
                )
                .await;
            }
            Some(kind) => seed_named_item(&db, parent, kind, "Parent").await,
            None => {}
        }
        let view = Uuid::new_v4();
        seed_folder_with_data(
            &db,
            view,
            BaseItemKind::UserView,
            "Movies",
            &format!(r#"{{"ViewType":"movies","DisplayParentId":"{parent}"}}"#),
            None,
        )
        .await;
        let item = fetch_item(&db, view).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        assert_eq!(*asks.lock().expect("asks"), [grouped]);
        assert_eq!(dto.child_count, Some(4));
    }

    /// `!parentId.Equals(view.Id)`: a view whose `DisplayParentId` is itself
    /// has no parent. Upstream does not fall back to its `ParentId` then, so
    /// the library that column names is not counted.
    #[tokio::test]
    async fn a_view_that_is_its_own_display_parent_does_not_fall_back_to_its_parent_id() {
        let db = test_db().await;
        let library = seed_library(&db, Some("movies")).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let view = Uuid::new_v4();
        seed_folder_with_data(
            &db,
            view,
            BaseItemKind::UserView,
            "Movies",
            &format!(r#"{{"ViewType":"movies","DisplayParentId":"{view}"}}"#),
            Some(library),
        )
        .await;
        let item = fetch_item(&db, view).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        assert!(asks.lock().expect("asks").is_empty());
        assert_eq!(dto.child_count, Some(0), "the fake browse is empty");
    }

    /// `GetChildCountBatch` asks for the distinct source ids: two views over
    /// one library on a page ask for it once, and each counts it.
    #[tokio::test]
    async fn two_views_over_one_library_ask_for_it_once() {
        let db = test_db().await;
        let library = seed_library(&db, Some("music")).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let mut views = Vec::new();
        for name in ["Music", "Music again"] {
            let view = Uuid::new_v4();
            seed_folder_with_data(
                &db,
                view,
                BaseItemKind::UserView,
                name,
                &format!(r#"{{"ViewType":"music","DisplayParentId":"{library}"}}"#),
                None,
            )
            .await;
            views.push(fetch_item(&db, view).await);
        }
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dtos = svc
            .get_base_item_dtos(&views, &child_count_options(), Some(&user), None, true)
            .await
            .unwrap();

        assert_eq!(*asks.lock().expect("asks"), [library]);
        assert!(
            dtos.iter().all(|dto| dto.child_count == Some(4)),
            "{dtos:?}"
        );
    }

    /// `GetChildCountSourceIds`: a view over one library, whatever its
    /// original-folder or movies/tvshows type, counts that library; a view of
    /// another type over the same library does not.
    #[rstest::rstest]
    #[case("music", true)]
    #[case("movies", true)]
    #[case("tvshows", true)]
    #[case("boxsets", true)]
    #[case("homevideos", true)]
    #[case("livetv", false)]
    #[case("playlists", false)]
    #[tokio::test]
    async fn a_view_over_one_library_counts_that_library(
        #[case] view_type: &str,
        #[case] counts_the_library: bool,
    ) {
        let db = test_db().await;
        let library = seed_library(&db, Some("music")).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let view = Uuid::new_v4();
        seed_folder_with_data(
            &db,
            view,
            BaseItemKind::UserView,
            "View",
            &format!(r#"{{"ViewType":"{view_type}","DisplayParentId":"{library}"}}"#),
            None,
        )
        .await;
        let item = fetch_item(&db, view).await;
        let counts = FakeCounts::default();
        let asks = Arc::clone(&counts.child_count_asks);
        let svc = child_count_service(db, counts);

        let dto = svc
            .get_base_item_dto(&item, &child_count_options(), Some(&user), None)
            .await
            .unwrap();

        if counts_the_library {
            assert_eq!(*asks.lock().expect("asks"), [library]);
            assert_eq!(dto.child_count, Some(4));
        } else {
            assert!(asks.lock().expect("asks").is_empty());
            assert_eq!(dto.child_count, Some(0), "the fake browse is empty");
        }
    }

    /// `UserRootFolder` is not a view, so `GetChildCountSourceIds` makes it its
    /// own source (v12.4 `DtoService.cs:750-760`): its own rows, the
    /// libraries.
    #[tokio::test]
    async fn child_count_is_real_for_the_user_root_folder() {
        let db = test_db().await;
        let root = Uuid::new_v4();
        seed_folder_item(
            &db,
            root,
            BaseItemKind::UserRootFolder,
            "Media Folders",
            None,
        )
        .await;
        // The root's own rows, its libraries. (`FakeCounts` reports a fixed 4
        // per parent, so what is under test is that the root is counted as
        // itself, not the sum.)
        for (kind, name) in [
            (BaseItemKind::CollectionFolder, "Movies"),
            (BaseItemKind::CollectionFolder, "Shows"),
        ] {
            seed_folder_item(&db, Uuid::new_v4(), kind, name, Some(root)).await;
        }
        let user = seed_user(&db, Uuid::new_v4()).await;
        let item = fetch_item(&db, root).await;
        let svc = service(db);
        let options = DtoOptions {
            fields: vec![ItemFields::ChildCount],
            ..DtoOptions::default()
        };

        let dto = svc
            .get_base_item_dto(&item, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.child_count, Some(4), "the root is counted as itself");
    }

    /// `BasePluginFolder.CanDelete() => false` (v10.11.8
    /// `MediaBrowser.Controller/Entities/BasePluginFolder.cs:24`), and
    /// `PlaylistsFolder : BasePluginFolder` — so the Playlists folder must
    /// report `CanDelete: false`, which live 10.11.8 does on both
    /// `GET /Library/MediaFolders` and `GET /Items?parentId=<root>`.
    ///
    /// This is a DTO-level test on purpose. `CanDelete` is resolved from the
    /// **stored** kind (`row_kind`, not `client_kind`), and the stored kind is
    /// `PlaylistsFolder` on a fresh or adopted 10.11.8 database — while an
    /// older Ferrofin wrote `ManualPlaylistsFolder` at the same path. A table
    /// that knew only the second spelling let the row fall through to the
    /// `_ => true` arm and served `CanDelete: true`, and no lab whose row had
    /// been adopted under the legacy type could see it. Both spellings are
    /// seeded here, both with a parent, so neither route can regress.
    ///
    /// The fake permissions reader grants deletion (`EnableContentDeletion`),
    /// so a `false` here can only come from the kind table — not from the
    /// user's `EnableContentDeletion` policy, which is the other half of
    /// C# `BaseItem.CanDelete(user)`.
    #[tokio::test]
    async fn the_playlists_plugin_folder_can_never_be_deleted() {
        let db = test_db().await;
        let root = Uuid::new_v4();
        seed_folder_item(
            &db,
            root,
            BaseItemKind::UserRootFolder,
            "Media Folders",
            None,
        )
        .await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let svc = service(db.clone());
        let options = DtoOptions {
            fields: vec![ItemFields::CanDelete],
            ..DtoOptions::default()
        };

        for kind in [
            BaseItemKind::PlaylistsFolder,
            BaseItemKind::ManualPlaylistsFolder,
        ] {
            let id = Uuid::new_v4();
            seed_folder_item(&db, id, kind, "Playlists", Some(root)).await;
            let item = fetch_item(&db, id).await;
            let dto = svc
                .get_base_item_dto(&item, &options, Some(&user), None)
                .await
                .unwrap();
            assert_eq!(
                dto.can_delete,
                Some(false),
                "{kind:?} is a BasePluginFolder — CanDelete() is a hard false"
            );
            // A library alongside it stays false too, and an ordinary media
            // folder stays true — so the assertion above is not a table that
            // simply says "no" to everything.
            assert_eq!(
                dto.type_,
                BaseItemKind::ManualPlaylistsFolder,
                "clients see GetClientTypeName() under either stored spelling"
            );
        }

        let plain = Uuid::new_v4();
        seed_folder_item(&db, plain, BaseItemKind::Folder, "Some Folder", Some(root)).await;
        crate::test_support::set_item_path(&db, plain, "/media/Some Folder").await;
        let item = fetch_item(&db, plain).await;
        let dto = svc
            .get_base_item_dto(&item, &options, Some(&user), None)
            .await
            .unwrap();
        assert_eq!(
            dto.can_delete,
            Some(true),
            "the permission is granted, so a deletable kind must still say true"
        );
    }

    /// `PlaylistsFolder.GetClientTypeName()` returns `"ManualPlaylistsFolder"`
    /// (v10.11.8 `Emby.Server.Implementations/Playlists/PlaylistsFolder.cs:50`),
    /// which is why 10.11.8 ships no class of that name yet every client sees
    /// that `Type`.
    #[test]
    fn playlists_folder_renders_as_manual_playlists_folder() {
        assert_eq!(
            client_kind(BaseItemKind::PlaylistsFolder),
            BaseItemKind::ManualPlaylistsFolder
        );
        assert_eq!(
            client_kind(BaseItemKind::LiveTvChannel),
            BaseItemKind::TvChannel
        );
        assert_eq!(client_kind(BaseItemKind::Movie), BaseItemKind::Movie);
    }

    /// A [`LibraryManager`] fake whose `get_item_by_id` hits the real DB, for
    /// the tests whose user may open every item that exists.
    struct DbBackedLibrary {
        db: Database,
    }

    #[async_trait]
    impl LibraryManager for DbBackedLibrary {
        async fn get_item_by_id(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
            Ok(fetch_item_opt(&self.db, id).await)
        }
        async fn get_visible_item_ids(
            &self,
            ids: &[Uuid],
            _user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<Uuid>, ServiceError> {
            let mut visible = Vec::with_capacity(ids.len());
            for &id in ids {
                if fetch_item_opt(&self.db, id).await.is_some() {
                    visible.push(id);
                }
            }
            Ok(visible)
        }
        async fn get_item_images(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn query_items(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        /// Every view is browsed as itself, its query left as asked.
        async fn apply_user_view_builder(
            &self,
            _query: &mut ferrofin_traits::options::InternalItemsQuery,
            _view: &BaseItemEntity,
        ) -> Result<(Option<BaseItemKind>, bool), ServiceError> {
            Ok((Some(BaseItemKind::UserView), false))
        }
        async fn get_item_ids(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<Uuid>, ServiceError> {
            Ok(vec![])
        }
        async fn get_item_list(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(vec![])
        }
        async fn get_latest_item_list(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
            _collection_type: ferrofin_model::data::CollectionType,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(vec![])
        }
        async fn update_items(
            &self,
            _items: &[BaseItemEntity],
            _parent_id: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn delete_item(
            &self,
            _id: Uuid,
            _options: &ferrofin_traits::options::DeleteOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_people(
            &self,
            _query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<PeopleEntity>, ServiceError> {
            Ok(vec![])
        }
        async fn get_people_names(
            &self,
            _query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<String>, ServiceError> {
            Ok(vec![])
        }
        async fn get_count(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<i32, ServiceError> {
            Ok(0)
        }
        async fn get_item_counts(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
            Ok(ferrofin_model::dto::ItemCounts::default())
        }
        async fn get_genres(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_studios(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_artists(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_music_genres(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_album_artists(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_query_filters_legacy(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
            Ok(ferrofin_model::querying::QueryFiltersLegacy::default())
        }
        async fn get_media_stream_languages(
            &self,
            _stream_type: ferrofin_model::entities::MediaStreamType,
            _query: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
        }
        async fn queue_library_scan(&self) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn attaches_people_from_the_library() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        let item = fetch_item(&db, id).await;

        let library = Arc::new(FakeLibrary {
            people: vec![PeopleEntity {
                id: Uuid::new_v4().to_string(),
                name: "Leonardo DiCaprio".into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            }],
            named_items: person_rows(&db, &["Leonardo DiCaprio"]).await,
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        let people = dto.people.as_ref().expect("people");
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].name.as_deref(), Some("Leonardo DiCaprio"));
        assert_eq!(people[0].type_, ferrofin_model::data::PersonKind::Actor);
    }

    #[tokio::test]
    async fn adopted_artist_links_use_the_existing_artist_item() {
        let db = test_db().await;
        let artist = Uuid::from_u128(0xAB40);
        crate::test_support::seed_named_item(
            &db,
            artist,
            BaseItemKind::MusicArtist,
            "Synthetic artist",
        )
        .await;
        crate::test_support::set_clean_name(&db, artist, "Synthetic artist").await;
        let clean = crate::text_util::get_clean_value("Synthetic artist");
        for kind in [
            ferrofin_db::enums::ItemValueType::Artist,
            ferrofin_db::enums::ItemValueType::AlbumArtist,
        ] {
            crate::test_support::seed_item_value(&db, artist, kind, "Synthetic artist").await;
        }
        let svc = service(db);
        let map = svc
            .resolve_by_name_ids(&[(BaseItemKind::MusicArtist, clean.clone())])
            .await
            .unwrap();
        assert_eq!(map[&BaseItemKind::MusicArtist][&clean], artist);
    }

    /// gl-1597: with the identity wired, a genre, music genre or studio name
    /// with no row links to the id its row is created with, as upstream's
    /// `GetGenreId`/`GetStudioId` derive it, not the nil id.
    #[test]
    fn a_by_name_link_with_no_row_derives_its_id() {
        let pf = Prefetched {
            by_name_identity: Some(crate::test_support::by_name_identity()),
            ..Prefetched::default()
        };
        assert_eq!(
            pf.by_name_id(BaseItemKind::Genre, "Adventure"),
            Uuid::parse_str("51CEC964-5B89-6084-D12B-259ACD05CCB1").expect("guid")
        );
        assert_eq!(
            pf.by_name_id(BaseItemKind::Studio, "Pixar"),
            Uuid::parse_str("A1384420-050B-89EA-581E-04C0DD9A83A8").expect("guid")
        );
    }

    #[tokio::test]
    async fn batched_value_ids_match_single_lookup() {
        let db = test_db().await;
        let vid = Uuid::new_v4();
        let clean = crate::text_util::get_clean_value("Warner Bros.");
        sql::query(
            r#"INSERT INTO "ItemValues" ("ItemValueId","CleanValue","Type","Value")
               VALUES (?1, ?2, 3, 'Warner Bros.')"#,
        )
        .bind(guid_to_db(vid))
        .bind(&clean)
        .execute(db.writer())
        .await
        .unwrap();
        let svc = service(db);

        // The batch resolver finds the stored id under its (type, clean) key.
        let map = svc
            .resolve_by_name_ids(&[(BaseItemKind::Studio, clean.clone())])
            .await
            .unwrap();
        assert_eq!(
            map.get(&BaseItemKind::Studio)
                .and_then(|m| m.get(&clean))
                .copied(),
            Some(vid)
        );

        // Prefetched::by_name_id reads the map without a query, and nil-s a name
        // with no row. With an empty clean cache it falls back to cleaning the
        // name itself, so an un-prefetched name still resolves.
        let pf = Prefetched {
            by_name_ids: map,
            ..Prefetched::default()
        };
        assert_eq!(pf.by_name_id(BaseItemKind::Studio, "Warner Bros."), vid);
        assert!(pf.by_name_id(BaseItemKind::Studio, "Nobody").is_nil());

        // ...and the cached clean value resolves the same id, for every spelling
        // that cleans to it.
        let pf = Prefetched {
            by_name_ids: pf.by_name_ids,
            clean_values: [("WARNER BROS.".to_owned(), clean.clone())]
                .into_iter()
                .collect(),
            ..Prefetched::default()
        };
        assert_eq!(pf.by_name_id(BaseItemKind::Studio, "WARNER BROS."), vid);
    }

    /// Studios/genres/artists must resolve to the SAME by-name items the
    /// per-name lookup found, for names whose clean form differs from the stored
    /// spelling — the page's cached clean keys are the join key against
    /// `BaseItems.CleanName` (and `ItemValues.CleanValue`, the fallback), so any
    /// normalization drift empties or misdirects these fields.
    ///
    /// The spellings below differ in case and diacritics, which the clean value
    /// folds along with punctuation and whitespace runs (C# 12 `GetCleanValue`:
    /// diacritics removed, lower-cased, every non-letter/digit a space,
    /// whitespace collapsed and trimmed).
    #[tokio::test]
    async fn by_name_ids_resolve_end_to_end_for_awkward_names() {
        let db = test_db().await;

        // Seed one ItemValues row per (type, clean value).
        let seed_value = |value_type: i32, name: &'static str| {
            let db = db.clone();
            async move {
                let vid = Uuid::new_v4();
                sql::query(
                    r#"INSERT INTO "ItemValues" ("ItemValueId","CleanValue","Type","Value")
                       VALUES (?1, ?2, ?3, ?4)"#,
                )
                .bind(guid_to_db(vid))
                .bind(crate::text_util::get_clean_value(name))
                .bind(value_type)
                .bind(name)
                .execute(db.writer())
                .await
                .unwrap();
                vid
            }
        };
        let studio_value = seed_value(3, "Warner Bros.").await;
        let genre_value = seed_value(2, "Sci-Fi").await;
        // The by-name rows, under ids unrelated to the value ids (an adopted
        // shape), so a link that fell back to the value id would show.
        let (studio_id, genre_id) = (Uuid::from_u128(0xA_9997), Uuid::from_u128(0xA_9998));
        for (id, kind, name) in [
            (studio_id, BaseItemKind::Studio, "Warner Bros."),
            (genre_id, BaseItemKind::Genre, "Sci-Fi"),
        ] {
            seed_named_item(&db, id, kind, name).await;
            crate::test_support::set_clean_name(&db, id, name).await;
        }
        // The artist is stored under BOTH value types, with different spellings
        // that share a clean value; neither value id is the link.
        let artist_id = seed_value(0, "Sigur Rós").await;
        let album_artist_id = seed_value(1, "sigur ros").await;
        // The browsable artist: a `MusicArtist` item with that clean name.
        let artist_item = Uuid::from_u128(0xA_9999);
        crate::test_support::seed_music_artist_item(&db, artist_item, "Sigur Rós").await;

        let movie = Uuid::from_u128(0xA_1234);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        sql::query(
            r#"UPDATE "BaseItems" SET "Studios" = 'WARNER BROS.', "Genres" = 'sci-fi'
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(movie))
        .execute(db.writer())
        .await
        .unwrap();
        let song = Uuid::from_u128(0xA_5678);
        seed_named_item(&db, song, BaseItemKind::Audio, "Song").await;
        sql::query(
            r#"UPDATE "BaseItems" SET "Artists" = 'sigur rós', "AlbumArtists" = 'Sigur ROS'
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(song))
        .execute(db.writer())
        .await
        .unwrap();

        let movie_row = fetch_item(&db, movie).await;
        let song_row = fetch_item(&db, song).await;
        let svc = service(db);
        // One page holding both rows: the batch prefetch builds the clean keys.
        let dtos = svc
            .get_base_item_dtos(
                &[movie_row, song_row],
                &DtoOptions::default(),
                None,
                None,
                true,
            )
            .await
            .unwrap();

        let studios = dtos[0].studios.as_ref().expect("studios");
        assert_eq!(studios[0].name.as_deref(), Some("WARNER BROS."));
        assert_eq!(studios[0].id, studio_id, "studio id");
        assert_ne!(studios[0].id, studio_value);
        let genres = dtos[0].genre_items.as_ref().expect("genre items");
        assert_eq!(genres[0].id, genre_id, "genre id");
        assert_ne!(genres[0].id, genre_value);

        // The links are the `MusicArtist` item whose clean name matches
        // (`FindArtists`), never an `ItemValues` id.
        let artists = dtos[1].artist_items.as_ref().expect("artist items");
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].id, artist_item, "performer links to the item");
        assert_ne!(artists[0].id, artist_id);
        assert_ne!(artists[0].id, album_artist_id);
        let album_artists = dtos[1].album_artists.as_ref().expect("album artists");
        assert_eq!(album_artists[0].id, artist_item, "album-artist id");
    }

    /// A music owner's genres link to `MusicGenre` rows, everyone else's to
    /// `Genre` rows — the scanner's split, so `AudioBook` (an `IHasMusicGenres`
    /// upstream) links to the `Genre` row its genre actually has.
    #[rstest::rstest]
    #[case(BaseItemKind::Audio, BaseItemKind::MusicGenre)]
    #[case(BaseItemKind::MusicAlbum, BaseItemKind::MusicGenre)]
    #[case(BaseItemKind::MusicVideo, BaseItemKind::MusicGenre)]
    #[case(BaseItemKind::MusicArtist, BaseItemKind::MusicGenre)]
    #[case(BaseItemKind::AudioBook, BaseItemKind::Genre)]
    #[case(BaseItemKind::Movie, BaseItemKind::Genre)]
    #[case(BaseItemKind::Series, BaseItemKind::Genre)]
    fn genre_links_follow_the_scanners_music_split(
        #[case] owner: BaseItemKind,
        #[case] expected: BaseItemKind,
    ) {
        let item = BaseItemEntity {
            type_: crate::item_type_lookup::stored_type_name(owner)
                .unwrap()
                .to_owned(),
            ..BaseItemEntity::default()
        };
        assert_eq!(genre_kind(&item), expected);
    }

    /// `GenreItems`/`Studios` link to the by-name ITEM a client can open
    /// (C# `GetGenreId`/`GetMusicGenreId`/`GetStudioId`), found by type and
    /// name — not to the `ItemValues` id, which on an adopted database is a
    /// random guid no row carries, and which a music genre's row never takes.
    #[tokio::test]
    async fn genre_and_studio_links_open_the_by_name_item() {
        use crate::test_support::{seed_item_value, set_clean_name};
        use ferrofin_db::enums::ItemValueType;
        let db = test_db().await;
        // An adopted shape: the by-name rows already exist under Jellyfin's
        // path-derived ids, unrelated to the `ItemValues` ids, so the scanner's
        // type-and-name guard adds no row of its own beside them.
        let (jazz, drama, acme, music_jazz) = (
            Uuid::from_u128(0xD_0003),
            Uuid::from_u128(0xD_0004),
            Uuid::from_u128(0xD_0005),
            Uuid::from_u128(0xD_0006),
        );
        for (id, kind, name) in [
            (jazz, BaseItemKind::Genre, "Jazz"),
            (drama, BaseItemKind::Genre, "Drama"),
            (acme, BaseItemKind::Studio, "Acme"),
            (music_jazz, BaseItemKind::MusicGenre, "Jazz"),
        ] {
            seed_named_item(&db, id, kind, name).await;
            set_clean_name(&db, id, name).await;
        }
        // A movie and an album share "Jazz": the album's genre is a music
        // genre, so it links to the `MusicGenre` row. "Blues" is music-only and
        // has no adopted row, so the scanner writes one (derived id).
        let movie = Uuid::from_u128(0xD_0001);
        seed_named_item(&db, movie, BaseItemKind::Movie, "Film").await;
        let album = Uuid::from_u128(0xD_0002);
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Record").await;
        for (id, value_type, value) in [
            (movie, ItemValueType::Genre, "Jazz"),
            (movie, ItemValueType::Genre, "Drama"),
            (movie, ItemValueType::Studios, "Acme"),
            (album, ItemValueType::Genre, "Jazz"),
            (album, ItemValueType::Genre, "Blues"),
        ] {
            seed_item_value(&db, id, value_type, value).await;
        }
        let music_genre =
            |name| crate::item_type_lookup::derive_item_id(BaseItemKind::MusicGenre, name).unwrap();

        let mut movie_row = fetch_item(&db, movie).await;
        movie_row.genres = Some("Jazz|Drama".to_owned());
        movie_row.studios = Some("Acme".to_owned());
        let mut album_row = fetch_item(&db, album).await;
        album_row.genres = Some("Jazz|Blues".to_owned());
        let svc = service(db);
        let dtos = svc
            .get_base_item_dtos(
                &[movie_row, album_row],
                &DtoOptions::default(),
                None,
                None,
                true,
            )
            .await
            .unwrap();

        let ids = |pairs: Option<&Vec<NameGuidPair>>| -> Vec<Uuid> {
            pairs.expect("pairs").iter().map(|p| p.id).collect()
        };
        assert_eq!(
            ids(dtos[0].genre_items.as_ref()),
            vec![jazz, drama],
            "a movie links to the Genre rows"
        );
        assert_eq!(ids(dtos[0].studios.as_ref()), vec![acme], "studio row");
        assert_eq!(
            ids(dtos[1].genre_items.as_ref()),
            vec![music_jazz, music_genre("Blues")],
            "an album links to the MusicGenre rows, not the movie's Genre row"
        );
        assert_ne!(music_jazz, music_genre("Jazz"));

        // With no row at all, a music genre takes the id its row will be
        // created with; a genre has nothing to fall back to.
        let empty = Prefetched::default();
        assert_eq!(
            empty.by_name_id(BaseItemKind::MusicGenre, "Bebop"),
            music_genre("Bebop")
        );
        assert!(empty.by_name_id(BaseItemKind::Genre, "Bebop").is_nil());
    }

    /// `DtoService` pairs only the distinct, non-blank artist names that match a
    /// `MusicArtist` item; the plain `Artists` list stays whole, and a track or
    /// album with no tags still carries empty arrays (the shape strict clients
    /// expect). A music video has artists but no album artists.
    #[tokio::test]
    async fn artist_pairs_cover_only_names_with_a_music_artist_item() {
        use crate::test_support::{seed_item_with_artists, seed_music_artist_item};
        let db = test_db().await;
        let artist = Uuid::from_u128(0xC_0001);
        seed_music_artist_item(&db, artist, "Known").await;
        let track = Uuid::from_u128(0xC_0002);
        seed_item_with_artists(
            &db,
            track,
            BaseItemKind::Audio,
            "Track",
            Some("Known|Known|Unknown|Known"),
            Some("Unknown|Known"),
        )
        .await;
        let bare = Uuid::from_u128(0xC_0003);
        seed_named_item(&db, bare, BaseItemKind::Audio, "Bare").await;
        let video = Uuid::from_u128(0xC_0004);
        seed_item_with_artists(
            &db,
            video,
            BaseItemKind::MusicVideo,
            "Clip",
            Some("Known"),
            Some("Known"),
        )
        .await;
        let mut rows = Vec::new();
        for id in [track, bare, video] {
            rows.push(fetch_item(&db, id).await);
        }
        let dtos = service(db)
            .get_base_item_dtos(&rows, &DtoOptions::default(), None, None, true)
            .await
            .unwrap();

        let names = |pairs: &Option<Vec<NameGuidPair>>| -> Vec<String> {
            pairs
                .as_ref()
                .expect("a list")
                .iter()
                .map(|pair| pair.name.clone().unwrap_or_default())
                .collect()
        };
        assert_eq!(
            dtos[0].artists.as_deref(),
            Some(
                &[
                    "Known".to_owned(),
                    "Known".to_owned(),
                    "Unknown".to_owned(),
                    "Known".to_owned()
                ][..]
            ),
            "the stored list is untouched"
        );
        assert_eq!(
            names(&dtos[0].artist_items),
            ["Known"],
            "distinct, linked only"
        );
        assert_eq!(dtos[0].artist_items.as_ref().unwrap()[0].id, artist);
        assert_eq!(names(&dtos[0].album_artists), ["Known"]);
        assert_eq!(
            dtos[0].album_artist.as_deref(),
            Some("Unknown"),
            "the first stored name"
        );

        assert_eq!(dtos[1].artists.as_deref(), Some(&[][..]));
        assert_eq!(names(&dtos[1].artist_items), Vec::<String>::new());
        assert_eq!(names(&dtos[1].album_artists), Vec::<String>::new());
        assert_eq!(dtos[1].album_artist, None);

        assert_eq!(names(&dtos[2].artist_items), ["Known"]);
        assert_eq!(dtos[2].album_artists, None, "IHasArtist only");
        assert_eq!(dtos[2].album_artist, None);
    }

    /// Every credit spelling on the page must resolve to the ONE by-name `Person`
    /// item (what favorites are written against), not to its per-credit row id.
    #[rstest::rstest]
    #[case("Leonardo DiCaprio", "LEONARDO DICAPRIO")]
    #[case("ΟΣ", "οσ")]
    #[case("Élodie", "elodie")]
    #[case("𐐀", "𐐨")]
    #[tokio::test]
    async fn people_ids_resolve_for_every_credit_spelling(
        #[case] name: &str,
        #[case] variant: &str,
    ) {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xB_1234);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        let person = Uuid::from_u128(0xB_5678);
        seed_named_item(&db, person, BaseItemKind::Person, name).await;
        let person_row = fetch_item(&db, person).await;
        let item = fetch_item(&db, movie).await;

        let library = Arc::new(FakeLibrary {
            people: vec![
                PeopleEntity {
                    id: Uuid::new_v4().to_string(),
                    name: name.into(),
                    person_type: Some("Actor".into()),
                    ..Default::default()
                },
                // The same person credited again with different casing — one
                // by-name item backs both.
                PeopleEntity {
                    id: Uuid::new_v4().to_string(),
                    name: variant.into(),
                    person_type: Some("Director".into()),
                    ..Default::default()
                },
            ],
            named_items: vec![person_row],
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        let people = dto.people.as_ref().expect("people");
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].id, person, "first spelling");
        assert_eq!(people[1].id, person, "second spelling");
    }

    /// `AttachPeople`'s order (`DtoService.cs:900-935`): `SortOrder ??
    /// int.MaxValue` first, then actors, guest stars, directors, writers,
    /// producers and composers (together), everyone else; ties keep the
    /// credit order. A row an older Ferrofin wrote carries its list position
    /// as its `SortOrder`, so its credits keep their stored order.
    #[rstest::rstest]
    #[case::sort_order_then_kind(
        &[
            ("Dir", "Director", None),
            ("Actor Two", "Actor", Some(1)),
            ("Wri", "Writer", None),
            ("Actor One", "Actor", Some(0)),
            ("Guest", "GuestStar", Some(5)),
            ("Prod", "Producer", None),
            ("Eng", "Engineer", None),
            ("Comp", "Composer", None),
            ("Guest Two", "GuestStar", None),
        ],
        &["Actor One", "Actor Two", "Guest", "Guest Two", "Dir", "Wri", "Prod", "Comp", "Eng"]
    )]
    #[case::list_position_as_sort_order(
        &[
            ("Dir", "Director", Some(0)),
            ("Actor", "Actor", Some(1)),
            ("Wri", "Writer", Some(2)),
        ],
        &["Dir", "Actor", "Wri"]
    )]
    #[tokio::test]
    async fn people_follow_attach_peoples_order(
        #[case] credits: &[(&str, &str, Option<i64>)],
        #[case] expected: &[&str],
    ) {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "Movie").await;
        let item = fetch_item(&db, movie).await;
        let library = Arc::new(FakeLibrary {
            people: credits
                .iter()
                .map(|(name, kind, order)| PeopleEntity {
                    id: Uuid::new_v4().to_string(),
                    name: (*name).to_owned(),
                    person_type: Some((*kind).to_owned()),
                    sort_order: *order,
                    ..Default::default()
                })
                .collect(),
            named_items: person_rows(
                &db,
                &credits.iter().map(|(name, _, _)| *name).collect::<Vec<_>>(),
            )
            .await,
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        let names: Vec<&str> = dto
            .people
            .as_ref()
            .expect("people")
            .iter()
            .filter_map(|p| p.name.as_deref())
            .collect();
        assert_eq!(names, expected);
    }

    /// `People[].Type` is the stored `PersonType` parsed the way upstream's
    /// `PeopleRepository` does (`Enum.TryParse<PersonKind>(row.PersonType, out
    /// var kind)`, `PeopleRepository.cs:346`, `:380`): every member name,
    /// case-sensitively; anything else leaves `Unknown`.
    #[tokio::test]
    async fn people_carry_every_stored_person_kind() {
        use ferrofin_model::json::enums::JsonEnum as _;
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "Movie").await;
        let item = fetch_item(&db, movie).await;
        let mut stored: Vec<(&str, &str)> = ferrofin_model::data::PersonKind::members()
            .iter()
            .map(|(name, _)| (*name, *name))
            .collect();
        stored.extend([("actor", "Unknown"), ("Colorer", "Unknown")]);
        let names: Vec<String> = Vec::from_fn(stored.len(), |order| format!("Person {order}"));
        let library = Arc::new(FakeLibrary {
            people: (0_i64..)
                .zip(&stored)
                .map(|(order, (kind, _))| PeopleEntity {
                    id: Uuid::new_v4().to_string(),
                    name: format!("Person {order}"),
                    person_type: Some((*kind).to_owned()),
                    sort_order: Some(order),
                    ..Default::default()
                })
                .collect(),
            named_items: person_rows(&db, &names.iter().map(String::as_str).collect::<Vec<_>>())
                .await,
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        let types: Vec<String> = dto
            .people
            .as_ref()
            .expect("people")
            .iter()
            .map(|person| person.type_.json_name().into_owned())
            .collect();
        let expected: Vec<&str> = stored.iter().map(|(_, kind)| *kind).collect();
        assert_eq!(types, expected);
    }

    #[tokio::test]
    async fn unicode_person_projection_keeps_distinct_clean_keys() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "Movie").await;
        let item = fetch_item(&db, movie).await;
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        let mut rows = Vec::new();
        let mut credits = Vec::new();
        // Full lowercase maps both to ος; invariant clean keys are οσ and ος.
        for (id, name) in ids.into_iter().zip(["ΟΣ", "ος"]) {
            seed_named_item(&db, id, BaseItemKind::Person, name).await;
            rows.push(fetch_item(&db, id).await);
            credits.push(PeopleEntity {
                name: name.into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            });
        }
        let library = Arc::new(FakeLibrary {
            people: credits,
            named_items: rows,
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        let people = dto.people.unwrap();
        assert_eq!(
            people.iter().map(|person| person.id).collect::<Vec<_>>(),
            ids
        );
    }

    /// The page's own images and the cast's images come out of ONE
    /// `BaseItemImageInfos` read, and each side must still land on its own DTO.
    ///
    /// The two used to be separate queries; merging them is only safe if the
    /// page rows keep their images (they are drained per item as it projects)
    /// AND the by-name `Person` rows keep theirs (they are read by name, and a
    /// person may also be sitting on the page).
    #[tokio::test]
    async fn page_and_cast_images_both_survive_the_single_image_read() {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xC_1234);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        seed_images(
            &db,
            movie,
            &[image_info(ImageType::Primary, "/m.jpg", None)],
        )
        .await;
        let person = Uuid::from_u128(0xC_5678);
        seed_named_item(&db, person, BaseItemKind::Person, "Leonardo DiCaprio").await;
        seed_images(
            &db,
            person,
            &[image_info(ImageType::Primary, "/p.jpg", None)],
        )
        .await;
        let person_row = fetch_item(&db, person).await;
        let item = fetch_item(&db, movie).await;

        let library = Arc::new(FakeLibrary {
            people: vec![PeopleEntity {
                id: Uuid::new_v4().to_string(),
                name: "Leonardo DiCaprio".into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            }],
            named_items: vec![person_row],
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert!(
            dto.image_tags
                .as_ref()
                .is_some_and(|tags| tags.contains_key(&ImageType::Primary)),
            "the page item keeps its own image"
        );
        let people = dto.people.as_ref().expect("people");
        assert!(
            people[0].primary_image_tag.is_some(),
            "the credited person keeps its cast art"
        );
    }

    /// gl-849: through the page prefetch, a credit's `PrimaryImageTag` hashes
    /// the PERSON's path (`GetTagAndFillBlurhash(dto, entity, Primary)`), read
    /// for the credited persons with a Primary image and expanded (an adopted
    /// `%MetadataPath%/People/…`), and the page item's own tag its own path.
    #[tokio::test]
    async fn a_credit_tag_hashes_the_persons_expanded_path() {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xC_1235);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        seed_images(
            &db,
            movie,
            &[image_info(ImageType::Primary, "/m.jpg", None)],
        )
        .await;
        let person = Uuid::from_u128(0xC_5679);
        seed_named_item(&db, person, BaseItemKind::Person, "Leonardo DiCaprio").await;
        seed_images(
            &db,
            person,
            &[image_info(ImageType::Primary, "/p.jpg", None)],
        )
        .await;
        for (id, path) in [
            (movie, "/media/M.mkv"),
            (person, "%MetadataPath%/People/L/Leonardo DiCaprio"),
        ] {
            let mut row = fetch_item(&db, id).await;
            row.path = Some(path.to_owned());
            save_item(&db, &row).await;
        }
        let person_row = fetch_item(&db, person).await;
        let item = fetch_item(&db, movie).await;
        let library = Arc::new(FakeLibrary {
            people: vec![PeopleEntity {
                id: Uuid::new_v4().to_string(),
                name: "Leonardo DiCaprio".into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            }],
            named_items: vec![person_row],
        });
        let root = tempfile::tempdir().expect("tmp");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc = service_with(db, library)
            .with_virtual_paths(VirtualPathExpander::from_paths(Arc::clone(&paths)));
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(
            dto.image_tags
                .as_ref()
                .and_then(|tags| tags.get(&ImageType::Primary))
                .map(String::as_str),
            Some("tag:/m.jpg@/media/M.mkv")
        );
        let people = dto.people.as_ref().expect("people");
        assert_eq!(
            people[0].primary_image_tag.as_deref(),
            Some(format!("tag:/p.jpg@{metadata}/People/L/Leonardo DiCaprio").as_str())
        );
    }

    /// Credit spellings whose *stored* form differs from every "tidy" convention
    /// a test would otherwise use: mixed case, leading/trailing and doubled
    /// internal whitespace, punctuation, accents, and non-Latin script. Paired
    /// with the name of the ONE by-name `Person` item that backs each in the
    /// tests' `FakeLibrary`, which resolves by clean value; the real manager
    /// reads a person by the id each spelling derives (`GetPerson`), so these
    /// pairs pin the prefetch's key convention, not which item a name opens.
    ///
    /// The clean value folds case and diacritics and NOTHING else (C#
    /// `GetCleanValue` is `RemoveDiacritics().ToLowerInvariant()`), so each
    /// pair differs only in those two dimensions — punctuation is carried
    /// through verbatim, and a pair that differed in it would be two different
    /// people to Jellyfin as much as to Ferrofin.
    ///
    /// The one exception is the surrounding whitespace on the Meryl Streep
    /// row: `LibraryManager::get_named_item` trims the name it looks up, where
    /// C# `TranslateQuery` passes `filter.Name` to `GetCleanValue` untrimmed.
    /// That trim is a Ferrofin divergence, and this row is what pins it.
    const AWKWARD_CREDITS: &[(&str, &str)] = &[
        // Mixed case: `to_lowercase()` is not the identity here.
        ("Robert De Niro", "Robert De Niro"),
        ("Andie MacDowell", "ANDIE MACDOWELL"),
        // Leading/trailing whitespace on the credit row: `get_named_item`
        // trims the name it looks up, so this still resolves to the tidy item.
        ("  Meryl Streep  ", "Meryl Streep"),
        // Doubled internal whitespace + an apostrophe, both carried through.
        ("Conan  O'Brien", "CONAN  O'BRIEN"),
        // Hyphenated given name.
        ("Jean-Luc Godard", "jean-luc godard"),
        // Accent on the credit, folded on the by-name item.
        ("Renée Zellweger", "Renee Zellweger"),
        // Accent on both sides — lowercasing this is NOT a no-op.
        ("Björk", "Björk"),
        // Non-Latin script.
        ("宮崎 駿", "宮崎 駿"),
    ];

    /// A slice index as a `u128`, for deriving distinct fixture ids.
    fn idx(i: usize) -> u128 {
        u128::try_from(i).expect("index fits")
    }

    /// The `person_ids_by_name` key convention, pinned END TO END: the prefetch
    /// builds the map and `attach_people` reads it, so the two sides must agree
    /// about the key for every one of [`AWKWARD_CREDITS`].
    ///
    /// If they ever disagree (one side lowercasing, trimming or cleaning while
    /// the other does not) every such cast member silently drops out of the
    /// credits, and nothing else in the suite would notice, because tidy ASCII
    /// names key the same under either convention.
    #[tokio::test]
    async fn person_ids_resolve_for_awkwardly_spelled_credits() {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xB_9001);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;

        // One by-name Person item per credit, plus one per-credit Peoples row
        // with a DIFFERENT id, so the credit's id is never mistaken for it.
        let mut person_rows = Vec::new();
        let mut expected = Vec::new();
        let mut credits = Vec::new();
        for (i, (credited_as, item_name)) in AWKWARD_CREDITS.iter().enumerate() {
            let person_id = Uuid::from_u128(0xB_9100 + idx(i));
            seed_named_item(&db, person_id, BaseItemKind::Person, item_name).await;
            person_rows.push(fetch_item(&db, person_id).await);
            expected.push(person_id);
            credits.push(PeopleEntity {
                id: Uuid::from_u128(0xB_9200 + idx(i)).to_string(),
                name: (*credited_as).into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            });
        }
        let item = fetch_item(&db, movie).await;

        let library = Arc::new(FakeLibrary {
            people: credits,
            named_items: person_rows,
        });
        let svc = service_with(db, library);
        let dto = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        let people = dto.people.as_ref().expect("people");
        assert_eq!(people.len(), AWKWARD_CREDITS.len());
        for (i, (credited_as, _)) in AWKWARD_CREDITS.iter().enumerate() {
            // The credit keeps its stored spelling…
            assert_eq!(
                people[i].name.as_deref(),
                Some(*credited_as),
                "credit name for {credited_as:?}"
            );
            // …and resolves to the by-name Person item, not the credit row.
            assert_eq!(
                people[i].id, expected[i],
                "by-name Person id for {credited_as:?}"
            );
        }
    }

    /// `GetBaseItemDtos` reads the credits of the items that support people
    /// only (`DtoService.cs:253`; `GetPeople(item)` answers `[]` for the
    /// rest): a credit stored on a music artist, as an `artist.nfo` scanned
    /// before the scan checked `SupportsPeople` left one, is not shown, while
    /// a movie's is, on the same page.
    #[tokio::test]
    async fn a_kind_without_people_shows_no_credits() {
        let db = test_db().await;
        let (movie, artist) = (Uuid::from_u128(0xB_9601), Uuid::from_u128(0xB_9602));
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        seed_named_item(&db, artist, BaseItemKind::MusicArtist, "A").await;
        let rows = [fetch_item(&db, movie).await, fetch_item(&db, artist).await];
        let library = Arc::new(FakeLibrary {
            people: vec![PeopleEntity {
                name: "Nfo Actor".into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            }],
            named_items: person_rows(&db, &["Nfo Actor"]).await,
        });
        let svc = service_with(db, library);
        let dtos = svc
            .get_base_item_dtos(&rows, &DtoOptions::default(), None, None, false)
            .await
            .unwrap();
        assert_eq!(dtos.len(), rows.len());
        for ((row, dto), expected) in rows.iter().zip(&dtos).zip([vec!["Nfo Actor"], vec![]]) {
            let names: Vec<&str> = dto
                .people
                .as_deref()
                .expect("People is requested")
                .iter()
                .filter_map(|person| person.name.as_deref())
                .collect();
            assert_eq!(names, expected, "{}", row.type_);
        }
    }

    /// The lookup half of the same convention, pinned in isolation: the map is
    /// keyed by the credit row's name EXACTLY as stored (the contract its doc
    /// comment states), and a credit whose name the prefetch never resolved to a
    /// `Person` item is dropped, as C# `AttachPeople` adds a `BaseItemPerson`
    /// only inside `dictionary.TryGetValue` (its `Peoples` row id is no item id
    /// a client could follow).
    #[tokio::test]
    async fn attach_people_looks_up_the_raw_stored_credit_name() {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xB_9301);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        let item = fetch_item(&db, movie).await;
        let svc = service(db);

        let mut credits = Vec::new();
        let mut by_name: HashMap<String, Uuid> = HashMap::new();
        let mut expected = Vec::new();
        for (i, (credited_as, _)) in AWKWARD_CREDITS.iter().enumerate() {
            let person_id = Uuid::from_u128(0xB_9400 + idx(i));
            // Registered under the RAW spelling — what the prefetch stores.
            by_name.insert((*credited_as).to_owned(), person_id);
            expected.push(person_id);
            credits.push(PeopleEntity {
                id: Uuid::from_u128(0xB_9500 + idx(i)).to_string(),
                name: (*credited_as).into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            });
        }
        // An unresolved credit is dropped, whatever its row id…
        let unresolved = Uuid::from_u128(0xB_95FF);
        credits.push(PeopleEntity {
            id: unresolved.to_string(),
            name: "Nobody At All".into(),
            person_type: Some("Actor".into()),
            ..Default::default()
        });
        // …a GUID or not.
        credits.push(PeopleEntity {
            id: "not-a-guid".into(),
            name: "Also Nobody".into(),
            person_type: Some("Actor".into()),
            ..Default::default()
        });

        let prefetched = Prefetched {
            people: [(movie, credits)].into_iter().collect(),
            person_ids_by_name: by_name,
            ..Prefetched::default()
        };
        let mut dto = BaseItemDto::default();
        svc.attach_people(&mut dto, &item, &prefetched)
            .await
            .unwrap();

        let people = dto.people.as_ref().expect("people");
        // Only the resolved credits survive.
        assert_eq!(people.len(), AWKWARD_CREDITS.len());
        for (i, (credited_as, _)) in AWKWARD_CREDITS.iter().enumerate() {
            assert_eq!(
                people[i].id, expected[i],
                "{credited_as:?} must be looked up under its raw stored spelling"
            );
        }
        assert!(
            people.iter().all(|p| p.id != unresolved),
            "an unresolved credit is not emitted with its `Peoples` row id"
        );
        assert!(
            people
                .iter()
                .all(|p| !matches!(p.name.as_deref(), Some("Nobody At All" | "Also Nobody"))),
            "unresolved credits are dropped"
        );
    }

    /// C# `AttachPeople` keeps only the persons the user may see
    /// (`.Where(i => user is null || i!.IsVisible(user))`): with a user, a
    /// person the parental check rejects leaves the credits; with none, every
    /// resolved credit stays.
    #[tokio::test]
    async fn a_person_the_user_may_not_see_leaves_the_credits() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        let item = fetch_item(&db, movie).await;
        let user = crate::test_support::seed_user(&db, Uuid::new_v4()).await;
        let mut named = person_rows(&db, &["Seen", "Unseen"]).await;
        named[1].tags = Some("Hidden".into());
        let credit = |name: &str| PeopleEntity {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            person_type: Some("Actor".into()),
            ..Default::default()
        };
        let library = Arc::new(FakeLibrary {
            people: vec![credit("Seen"), credit("Unseen")],
            named_items: named,
        });
        let svc = service_with(db, library);
        let credited = |dto: BaseItemDto| -> Vec<String> {
            dto.people
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| p.name)
                .collect()
        };

        let for_user = svc
            .get_base_item_dto(&item, &DtoOptions::default(), Some(&user), None)
            .await
            .unwrap();
        assert_eq!(credited(for_user), ["Seen"]);
        let for_nobody = svc
            .get_base_item_dto(&item, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(credited(for_nobody), ["Seen", "Unseen"]);
    }

    /// A visibility check that fails leaves the page's credits out rather
    /// than showing persons the user may not see, and so does a failed lookup
    /// of the persons. The page still answers.
    #[rstest::rstest]
    #[case::visibility_check("Fail")]
    #[case::person_lookup("FailLookup")]
    #[tokio::test]
    async fn a_failed_person_read_leaves_the_credits_out(#[case] failing: &str) {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        let item = fetch_item(&db, movie).await;
        let user = crate::test_support::seed_user(&db, Uuid::new_v4()).await;
        let mut named = person_rows(&db, &["Anyone"]).await;
        named[0].tags = Some(failing.into());
        let library = Arc::new(FakeLibrary {
            people: vec![PeopleEntity {
                id: Uuid::new_v4().to_string(),
                name: "Anyone".into(),
                person_type: Some("Actor".into()),
                ..Default::default()
            }],
            named_items: named,
        });
        let dto = service_with(db, library)
            .get_base_item_dto(&item, &DtoOptions::default(), Some(&user), None)
            .await
            .unwrap();
        assert_eq!(dto.people, Some(Vec::new()));
    }

    /// C# `AttachPeople` tags a person's primary image with
    /// `GetTagAndFillBlurhash`: its blurhash lands on the item's
    /// `ImageBlurHashes`, and the person's own `ImageBlurHashes` is the item's
    /// map filtered to the person's tag — every image type the item has, empty
    /// but for that one entry.
    #[tokio::test]
    async fn a_person_carries_the_blurhash_of_its_primary_image() {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xB_9701);
        seed_named_item(&db, movie, BaseItemKind::Movie, "M").await;
        let item = fetch_item(&db, movie).await;
        let svc = service(db);
        let person = Uuid::from_u128(0xB_9702);
        let image = ItemImageInfo {
            path: "/people/someone/folder.jpg".into(),
            image_type: ImageType::Primary,
            date_modified: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
            width: 10,
            height: 10,
            blur_hash: Some("LKO2?U%2Tw=w".into()),
        };
        let prefetched = Prefetched {
            people: [(
                movie,
                vec![PeopleEntity {
                    id: Uuid::from_u128(0xB_9703).to_string(),
                    name: "Someone".into(),
                    person_type: Some("Actor".into()),
                    ..Default::default()
                }],
            )]
            .into_iter()
            .collect(),
            person_ids_by_name: [("Someone".to_owned(), person)].into_iter().collect(),
            person_images: [(person, vec![image.clone()])].into_iter().collect(),
            person_paths: [(person, "/metadata/People/S/Someone".to_owned())]
                .into_iter()
                .collect(),
            ..Prefetched::default()
        };
        // Whatever the map already holds when the people are attached (in C#
        // and here the item's own images are attached afterwards, onto a fresh
        // map, so in a page this is the hashes of the persons before): the
        // person's copy keeps every image type, empty but for its own entry.
        let mut dto = BaseItemDto {
            image_blur_hashes: Some(
                [(
                    ImageType::Backdrop,
                    [("backdrop-tag".to_owned(), "backdrop-hash".to_owned())]
                        .into_iter()
                        .collect(),
                )]
                .into_iter()
                .collect(),
            ),
            ..BaseItemDto::default()
        };
        svc.attach_people(&mut dto, &item, &prefetched)
            .await
            .unwrap();

        // The tag hashes the PERSON's path (gl-849), not the item's.
        let tag = svc
            .image_tag(Some("/metadata/People/S/Someone"), &image)
            .await
            .expect("tag");
        assert_eq!(
            tag,
            "tag:/people/someone/folder.jpg@/metadata/People/S/Someone"
        );
        let people = dto.people.as_ref().expect("people");
        assert_eq!(people[0].primary_image_tag.as_deref(), Some(tag.as_str()));
        let person_hash: HashMap<String, String> = [(tag.clone(), "LKO2?U%2Tw=w".to_owned())]
            .into_iter()
            .collect();
        assert_eq!(
            people[0].image_blur_hashes,
            Some(
                [
                    (ImageType::Backdrop, HashMap::new()),
                    (ImageType::Primary, person_hash.clone()),
                ]
                .into_iter()
                .collect()
            )
        );
        let item_hashes = dto.image_blur_hashes.as_ref().expect("item blurhashes");
        assert_eq!(item_hashes.get(&ImageType::Primary), Some(&person_hash));
        assert_eq!(
            item_hashes[&ImageType::Backdrop]["backdrop-tag"],
            "backdrop-hash"
        );

        // With no map yet and no blurhash on the person's image, the person
        // has no map either (C# `dto.ImageBlurHashes is not null` is false).
        let unhashed = ItemImageInfo {
            blur_hash: None,
            ..image
        };
        let prefetched = Prefetched {
            person_images: [(person, vec![unhashed])].into_iter().collect(),
            ..prefetched
        };
        let mut dto = BaseItemDto::default();
        svc.attach_people(&mut dto, &item, &prefetched)
            .await
            .unwrap();
        let people = dto.people.as_ref().expect("people");
        assert!(people[0].primary_image_tag.is_some());
        assert_eq!(people[0].image_blur_hashes, None);
    }

    /// The clean lookup key the projection uses must be byte-identical to
    /// `get_clean_value` for every name — a divergence silently empties
    /// Genres/Studios/Artists/People instead of failing loudly.
    #[tokio::test]
    async fn clean_lookup_keys_match_get_clean_value_for_awkward_names() {
        const NAMES: &[&str] = &[
            "Warner Bros.",
            "warner bros",
            "WARNER BROS.",
            "  Leading And Trailing  ",
            "Ångström Þéâtre",
            "Motörhead",
            "Amélie",
            "AC/DC",
            "Sigur Rós & Björk",
            "Beyoncé feat. Jay-Z",
            "  ",
            "",
            "20th Century Fox",
            "!!!",
        ];

        let db = test_db().await;
        let svc = service(db.clone());

        // A stored row for every distinct clean value, so a wrong key is a
        // missing id rather than a coincidental match.
        let mut expected: HashMap<String, Uuid> = HashMap::new();
        for name in NAMES {
            let clean = crate::text_util::get_clean_value(name);
            if expected.contains_key(&clean) {
                continue;
            }
            let vid = Uuid::new_v4();
            sql::query(
                r#"INSERT INTO "ItemValues" ("ItemValueId","CleanValue","Type","Value")
                   VALUES (?1, ?2, 3, ?3)"#,
            )
            .bind(guid_to_db(vid))
            .bind(&clean)
            .bind(*name)
            .execute(db.writer())
            .await
            .unwrap();
            expected.insert(clean, vid);
        }

        // The prefetched (cached-clean) path and the uncached fallback path must
        // agree with each other AND with a fresh get_clean_value lookup.
        let pairs: Vec<(BaseItemKind, String)> = NAMES
            .iter()
            .map(|n| (BaseItemKind::Studio, crate::text_util::get_clean_value(n)))
            .collect();
        let by_name_ids = svc.resolve_by_name_ids(&pairs).await.unwrap();
        let cached = Prefetched {
            by_name_ids: by_name_ids.clone(),
            clean_values: NAMES
                .iter()
                .map(|n| ((*n).to_owned(), crate::text_util::get_clean_value(n)))
                .collect(),
            ..Prefetched::default()
        };
        let uncached = Prefetched {
            by_name_ids,
            ..Prefetched::default()
        };
        for name in NAMES {
            let want = expected
                .get(&crate::text_util::get_clean_value(name))
                .copied()
                .expect("seeded id");
            assert_eq!(
                cached.clean_key(name).as_ref(),
                crate::text_util::get_clean_value(name),
                "clean key diverged for {name:?}"
            );
            assert_eq!(
                cached.by_name_id(BaseItemKind::Studio, name),
                want,
                "cached id for {name:?}"
            );
            assert_eq!(
                uncached.by_name_id(BaseItemKind::Studio, name),
                want,
                "uncached id for {name:?}"
            );
        }
    }

    #[tokio::test]
    async fn media_sources_include_merged_alternate_versions() {
        let db = test_db().await;
        let id = Uuid::from_u128(0xA16);
        seed_named_item(&db, id, BaseItemKind::Movie, "Heat").await;
        let item = fetch_item(&db, id).await;
        let svc = service(db);

        let options = DtoOptions {
            fields: vec![ItemFields::MediaSources],
            ..DtoOptions::default()
        };
        // FakeSources reports one alternate version per primary: the DTO's
        // sources are the primary's static source plus the alternate's, on the
        // single-item path and the batch path alike.
        let dto = svc
            .get_base_item_dto(&item, &options, None, None)
            .await
            .unwrap();
        let sources = dto.media_sources.expect("sources");
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[1].path.as_deref(), Some("/media/alt.mkv"));

        let batch = svc
            .get_base_item_dtos(std::slice::from_ref(&item), &options, None, None, true)
            .await
            .unwrap();
        let batch_sources = batch[0].media_sources.as_ref().expect("batch sources");
        assert_eq!(batch_sources.len(), 2);
        assert_eq!(batch_sources[1].path.as_deref(), Some("/media/alt.mkv"));

        // Every source carries ITS OWN attachments (C# `MediaAttachments =
        // MediaSourceManager.GetMediaAttachments(item.Id)`), on both paths.
        let own = |s: &MediaSourceInfo| {
            s.media_attachments
                .iter()
                .map(|a| a.file_name.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let alt_id = Uuid::parse_str(sources[1].id.as_deref().unwrap()).unwrap();
        assert_eq!(own(&sources[0]), [format!("{}.ttf", id.simple())]);
        assert_eq!(own(&sources[1]), [format!("{}.ttf", alt_id.simple())]);
        assert_eq!(own(&batch_sources[0]), [format!("{}.ttf", id.simple())]);
        assert_eq!(own(&batch_sources[1]), [format!("{}.ttf", alt_id.simple())]);
    }

    // The two book kinds project the fields Jellyfin's DtoService gives them —
    // and, just as importantly, not the ones it withholds. An audiobook is an
    // `Audio` but hangs off its books library, so the `AlbumEntity` lookup
    // (`FindParent<MusicAlbum>`) finds nothing and no AlbumId is emitted;
    // pointing it at the collection folder would send jellyfin-web's
    // now-playing bar to a page that is not an album.
    #[tokio::test]
    async fn book_kinds_project_the_fields_jellyfin_gives_them() {
        let db = test_db().await;
        let library = Uuid::new_v4();
        let album = Uuid::new_v4();
        // The parents are real rows: `FindParent<MusicAlbum>()` walks the
        // stored chain and only a `MusicAlbum` row counts.
        seed_folder_item(&db, library, BaseItemKind::CollectionFolder, "Books", None).await;
        seed_folder_item(&db, album, BaseItemKind::MusicAlbum, "The Wall", None).await;
        let (book_id, audiobook_id, track_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_named_item(&db, book_id, BaseItemKind::Book, "A Study in Scarlet").await;
        seed_named_item(&db, audiobook_id, BaseItemKind::AudioBook, "The Hobbit").await;
        seed_named_item(&db, track_id, BaseItemKind::Audio, "In the Flesh").await;

        let mut book = fetch_item(&db, book_id).await;
        book.series_name = Some("Sherlock Holmes".to_owned());
        let mut audiobook = fetch_item(&db, audiobook_id).await;
        audiobook.parent_id = Some(guid_to_db(library));
        audiobook.series_name = Some("Sprawl".to_owned());
        let mut track = fetch_item(&db, track_id).await;
        track.parent_id = Some(guid_to_db(album));

        let svc = service(db);
        let dto = async |item| {
            svc.get_base_item_dto(item, &DtoOptions::default(), None, None)
                .await
                .unwrap()
        };

        // `SetBookProperties` projects a book's series…
        let book_dto = dto(&book).await;
        assert_eq!(book_dto.series_name.as_deref(), Some("Sherlock Holmes"));
        // …and a Book is not `IHasMediaSources`, so IsFolder stays absent.
        assert_eq!(book_dto.is_folder, None);

        let audiobook_dto = dto(&audiobook).await;
        assert_eq!(
            audiobook_dto.album_id, None,
            "an audiobook's parent is its library, not a MusicAlbum"
        );
        assert_eq!(audiobook_dto.is_folder, Some(false));
        assert_eq!(
            audiobook_dto.series_name, None,
            "upstream has no SetAudioBookProperties"
        );

        // A real track still links back to its album row.
        assert_eq!(dto(&track).await.album_id, Some(album));
    }

    /// A synthetic Live TV channel entity, as `ferrofin-livetv` builds them
    /// (`type_` is the stored `LiveTvChannel` name; no path — the tuner URL is
    /// resolved at stream time, exactly like upstream's channel items).
    fn live_tv_channel_entity(id: Uuid) -> BaseItemEntity {
        BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: "MediaBrowser.Controller.LiveTv.LiveTvChannel".to_owned(),
            name: Some("Parity One".to_owned()),
            media_type: Some("Video".to_owned()),
            sort_name: Some("0000000001.00000-Parity One".to_owned()),
            date_created: Some(Utc.with_ymd_and_hms(2026, 8, 23, 18, 0, 0).unwrap()),
            is_folder: false,
            ..BaseItemEntity::default()
        }
    }

    // The Live TV channel kind hooks: C# `LiveTvChannel` overrides LocationType
    // to Remote, IsFolder to false (IHasMediaSources), CanDelete to false, the
    // client type name to "TvChannel", and its media sources to the one
    // Placeholder source with empty MediaStreams.
    #[tokio::test]
    async fn live_tv_channel_dto_carries_the_upstream_overrides() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        let entity = live_tv_channel_entity(id);
        let svc = service(db);

        let dto = svc
            .get_base_item_dto(&entity, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.type_, BaseItemKind::TvChannel);
        assert_eq!(
            dto.location_type,
            Some(ferrofin_model::entities::LocationType::Remote)
        );
        assert_eq!(dto.is_folder, Some(false));
        assert_eq!(dto.can_delete, Some(false));
        assert_eq!(dto.can_download, Some(false));
        assert_eq!(dto.media_type, MediaType::Video);
        assert_eq!(
            dto.sort_name.as_deref(),
            Some("0000000001.00000-Parity One")
        );
        assert!(dto.date_created.is_some());
        // The all-fields channel detail carries a present-and-empty stream list
        // (C# assigns `GetMediaStreams()` = [] for every IHasMediaSources).
        assert_eq!(dto.media_streams, Some(Vec::new()));
        // v12 assigns Chapters for every kind (DtoService.cs:1358-1361); a
        // channel owns none, so it carries `[]`.
        assert_eq!(dto.chapters, Some(Vec::new()));

        let sources = dto.media_sources.expect("placeholder media source");
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.id.as_deref(), Some(id.simple().to_string().as_str()));
        assert_eq!(
            source.type_,
            ferrofin_model::dto::MediaSourceType::Placeholder
        );
        assert_eq!(
            source.protocol,
            ferrofin_model::media_info::MediaProtocol::File
        );
        assert!(source.is_infinite_stream, "no runtime → infinite");
        assert!(
            source.media_streams.is_empty(),
            "{:?}",
            source.media_streams
        );
        assert_eq!(source.path, None);
    }

    // The Live TV programme kind hooks: "Program" client type name, no
    // LocationType, no IsFolder, CanDelete/CanDownload false, MediaType
    // passes through as Unknown, and no media sources (a programme is not
    // IHasMediaSources).
    #[tokio::test]
    async fn live_tv_program_dto_omits_location_and_folder_and_sources() {
        let db = test_db().await;
        let channel = Uuid::new_v4();
        let entity = BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
            type_: "MediaBrowser.Controller.LiveTv.LiveTvProgram".to_owned(),
            name: Some("Parity Show".to_owned()),
            media_type: Some("Unknown".to_owned()),
            channel_id: Some(ferrofin_db::store::guid_to_db(channel)),
            parent_id: Some(ferrofin_db::store::guid_to_db(channel)),
            end_date: Some(Utc.with_ymd_and_hms(2026, 8, 23, 19, 0, 0).unwrap()),
            run_time_ticks: Some(36_000_000_000),
            genres: Some("News".to_owned()),
            tags: Some("News".to_owned()),
            is_folder: false,
            ..BaseItemEntity::default()
        };
        let svc = service(db);

        let dto = svc
            .get_base_item_dto(&entity, &DtoOptions::default(), None, None)
            .await
            .unwrap();

        assert_eq!(dto.type_, BaseItemKind::Program);
        assert_eq!(
            dto.location_type, None,
            "C# skips LocationType for programmes"
        );
        assert_eq!(dto.is_folder, None, "not a folder, not IHasMediaSources");
        assert_eq!(dto.can_delete, Some(false));
        assert_eq!(dto.can_download, Some(false));
        assert_eq!(dto.media_type, MediaType::Unknown);
        assert_eq!(dto.media_sources, None);
        assert_eq!(dto.media_streams, None);
        assert_eq!(
            dto.chapters,
            Some(Vec::new()),
            "v12 assigns Chapters for every kind; a programme owns none"
        );
        assert_eq!(dto.channel_id, Some(channel));
        assert_eq!(dto.parent_id, Some(channel));
        assert_eq!(dto.run_time_ticks, Some(36_000_000_000));
        assert_eq!(dto.genres, Some(vec!["News".to_owned()]));
        assert_eq!(dto.tags, Some(vec!["News".to_owned()]));
    }

    /// gl-850: `dto.ParentId = item.DisplayParentId` (`DtoService.cs:1237-1240`),
    /// `dto.SeasonId`/`SeriesId = episode.SeasonId`/`SeriesId` (`:1531-1532`) and
    /// `dto.SeriesId = season.SeriesId` (`:1594`) assign a non-nullable `Guid`,
    /// so an empty one is kept and `JsonNullableGuidConverter` writes it as
    /// `null`: the key is there, valued `null`. Not requested, `ParentId` is left
    /// out.
    #[tokio::test]
    async fn an_empty_parent_season_or_series_id_is_sent_as_null() {
        let svc = service(test_db().await);
        let row = |type_: &str| BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
            type_: type_.to_owned(),
            name: Some("Parentless".to_owned()),
            ..BaseItemEntity::default()
        };
        let json = |dto: &BaseItemDto| serde_json::to_value(dto).expect("serialises");

        let genre = row("MediaBrowser.Controller.Entities.Genre");
        let dto = svc
            .get_base_item_dto(&genre, &DtoOptions::default(), None, None)
            .await
            .unwrap();
        assert_eq!(json(&dto).get("ParentId"), Some(&serde_json::Value::Null));
        let without = DtoOptions {
            fields: Vec::new(),
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&genre, &without, None, None)
            .await
            .unwrap();
        assert_eq!(json(&dto).get("ParentId"), None, "not requested");

        let episode = row("MediaBrowser.Controller.Entities.TV.Episode");
        let dto = svc
            .get_base_item_dto(&episode, &without, None, None)
            .await
            .unwrap();
        let episode = json(&dto);
        assert_eq!(episode.get("SeasonId"), Some(&serde_json::Value::Null));
        assert_eq!(episode.get("SeriesId"), Some(&serde_json::Value::Null));

        let season = row("MediaBrowser.Controller.Entities.TV.Season");
        let dto = svc
            .get_base_item_dto(&season, &without, None, None)
            .await
            .unwrap();
        assert_eq!(json(&dto).get("SeriesId"), Some(&serde_json::Value::Null));

        // A stored id is still sent as itself.
        let (season_id, series_id) = (Uuid::new_v4(), Uuid::new_v4());
        let mut episode = row("MediaBrowser.Controller.Entities.TV.Episode");
        episode.season_id = Some(ferrofin_db::store::guid_to_db(season_id));
        episode.series_id = Some(ferrofin_db::store::guid_to_db(series_id));
        let parent_only = DtoOptions {
            fields: vec![ItemFields::ParentId],
            ..DtoOptions::default()
        };
        let dto = svc
            .get_base_item_dto(&episode, &parent_only, None, None)
            .await
            .unwrap();
        assert_eq!(
            (dto.parent_id, dto.season_id, dto.series_id),
            (Some(season_id), Some(season_id), Some(series_id))
        );
    }

    /// `BaseItem.DisplayPreferencesId` is `thisType.FullName.GetMD5()`, so it is
    /// per-TYPE. Pinned against the values a live 10.11.8 returns.
    #[test]
    fn display_preferences_id_is_the_type_name_md5() {
        let item = Uuid::from_u128(0xD1D1);
        assert_eq!(
            display_preferences_id(BaseItemKind::Year, item),
            "ff93de5e82fcf2878bb0087b4854a1a5"
        );
        assert_eq!(
            display_preferences_id(BaseItemKind::Movie, item),
            "dbf7709c41faaa746463d67978eb863d"
        );
        // Two items of the same kind SHARE the id — the whole point of the field.
        assert_eq!(
            display_preferences_id(BaseItemKind::Movie, Uuid::from_u128(0xD2D2)),
            display_preferences_id(BaseItemKind::Movie, item)
        );
    }

    /// The two kinds that keep the item id: `typeof(Folder)` (the C# equality
    /// test) and `CollectionFolder`, which overrides the property with `=> Id`.
    #[test]
    fn folders_keep_their_own_display_preferences_id() {
        let item = Uuid::from_u128(0xD3D3);
        let simple = item.simple().to_string();
        assert_eq!(display_preferences_id(BaseItemKind::Folder, item), simple);
        assert_eq!(
            display_preferences_id(BaseItemKind::CollectionFolder, item),
            simple
        );
        // A `UserView` has no override, so it hashes like everything else.
        assert_ne!(display_preferences_id(BaseItemKind::UserView, item), simple);
    }

    /// `ItemCounts.TotalItemCount()` sums ELEVEN counts, `BoxSetCount` and
    /// `BookCount` included (`ItemCounts.cs:84-87`).
    #[test]
    fn total_item_count_includes_box_sets_and_books() {
        let counts = ferrofin_model::dto::ItemCounts {
            movie_count: 1,
            series_count: 1,
            episode_count: 1,
            artist_count: 1,
            program_count: 1,
            trailer_count: 1,
            song_count: 1,
            album_count: 1,
            music_video_count: 1,
            box_set_count: 1,
            book_count: 1,
            item_count: 99,
        };
        assert_eq!(total_item_count(&counts), 11);
    }

    #[tokio::test]
    async fn saved_playback_permission_controls_single_and_page_play_access() {
        use ferrofin_model::{library::PlayAccess, users::UserPolicy};
        use ferrofin_traits::library::UserManager;

        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let manager = crate::FerrofinUserManager::new(db.clone());
        let (svc, _tmp) = service_with_real_permissions(&db).await;
        let options = DtoOptions {
            fields: vec![ItemFields::PlayAccess],
            enable_user_data: false,
            ..DtoOptions::default()
        };
        let mut rows = Vec::new();
        for kind in [
            BaseItemKind::Movie,
            BaseItemKind::Audio,
            BaseItemKind::Folder,
        ] {
            let id = Uuid::new_v4();
            seed_named_item(&db, id, kind, "Playable item").await;
            rows.push(fetch_item(&db, id).await);
        }

        for admin in [false, true] {
            for enabled in [false, true, false] {
                manager
                    .update_policy(
                        user_id,
                        &UserPolicy {
                            is_administrator: admin,
                            enable_media_playback: enabled,
                            ..UserPolicy::default()
                        },
                    )
                    .await
                    .unwrap();
                let want = Some(if enabled {
                    PlayAccess::Full
                } else {
                    PlayAccess::None
                });
                let page = svc
                    .get_base_item_dtos(&rows, &options, Some(&user), None, true)
                    .await
                    .unwrap();
                for (row, dto) in rows.iter().zip(page) {
                    assert_eq!(dto.play_access, want, "page: admin={admin}");
                    let single = svc
                        .get_base_item_dto(row, &options, Some(&user), None)
                        .await
                        .unwrap();
                    assert_eq!(single.play_access, want, "single: admin={admin}");
                }
            }
        }
        let anonymous = svc
            .get_base_item_dto(&rows[0], &options, None, None)
            .await
            .unwrap();
        assert_eq!(anonymous.play_access, None);
        let omitted = svc
            .get_base_item_dto(
                &rows[0],
                &DtoOptions {
                    fields: vec![],
                    ..options
                },
                Some(&user),
                None,
            )
            .await
            .unwrap();
        assert_eq!(omitted.play_access, None);
    }

    // ---- CanDelete(user): one answer for the DTO and the delete endpoints ----

    /// A DTO service over the REAL permission reader, so `CanDelete` sees the
    /// users' stored "Allow media deletion" settings.
    async fn service_with_real_permissions(
        db: &Database,
    ) -> (FerrofinDtoService, tempfile::TempDir) {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            tmp.path(),
            tmp.path().join("log"),
            tmp.path().join("config"),
            tmp.path().join("cache"),
            tmp.path().join("web"),
        ));
        let config = crate::configuration_manager::FerrofinServerConfigurationManager::load(paths)
            .await
            .expect("config");
        let user_data =
            crate::user_data_manager::FerrofinUserDataManager::new(db.clone(), Arc::new(config));
        let svc = FerrofinDtoService::new(
            db.clone(),
            "server-1".into(),
            Arc::new(FakeLibrary::default()),
            Arc::new(user_data),
            Arc::new(FakeCounts::default()),
            Arc::new(FakeImages),
            Arc::new(FakeSources::default()),
            Arc::new(FakeChapters),
            Arc::new(FakeTrickplay),
        );
        (svc, tmp)
    }

    /// A single item's DTO `CanDelete` and `DtoService::can_delete` — which
    /// the delete endpoints answer `401` by — give the same answer for every
    /// user and item, and that answer is upstream's `BaseItem.CanDelete(User)`;
    /// a page of items agrees too, except for a playlist, which upstream's
    /// `GetBaseItemDtos` shows deletable to everyone (it calls the
    /// non-virtual `CanDelete(user, allCollectionFolders)`, which the
    /// playlist's owner override does not reach — `DtoService.cs:182-186,
    /// 422-428` at master):
    ///
    /// - media needs "Allow media deletion", or "Allow media deletion from"
    ///   naming the item's library — found through a Ferrofin-scanned tree
    ///   (the library owns the movie) and a Jellyfin-scanned one (the movie
    ///   sits in a physical folder the library lists as a location);
    /// - an administrator without the deletion permission cannot delete
    ///   media, but deletes collections and any playlist;
    /// - a collection needs collection management or administrator;
    /// - a playlist is its owner's (or an administrator's).
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn can_delete_agrees_with_the_dto_for_every_user_and_item() {
        use ferrofin_db::enums::PermissionKind as P;
        let db = test_db().await;
        let library_a = Uuid::from_u128(0xA0);
        let library_b = Uuid::from_u128(0xB0);
        seed_item_with_data(
            &db,
            library_a,
            BaseItemKind::CollectionFolder,
            "A",
            r#"{"PhysicalLocationsList":["/media/a2"]}"#,
        )
        .await;
        seed_named_item(&db, library_b, BaseItemKind::CollectionFolder, "B").await;
        // Ferrofin's tree: the library owns its items.
        let movie_a = Uuid::from_u128(0xA1);
        seed_child_item(&db, movie_a, BaseItemKind::Movie, "In A", library_a).await;
        crate::test_support::set_item_path(&db, movie_a, "/media/a/In A.mkv").await;
        let movie_b = Uuid::from_u128(0xB1);
        seed_child_item(&db, movie_b, BaseItemKind::Movie, "In B", library_b).await;
        crate::test_support::set_item_path(&db, movie_b, "/media/b/In B.mkv").await;
        // Jellyfin's tree: aggregate → physical folder → movie, and an extra
        // owned by that movie (reached through `GetOwner()`).
        let aggregate = Uuid::from_u128(0xC0);
        let physical = Uuid::from_u128(0xC1);
        let adopted = Uuid::from_u128(0xC2);
        let extra = Uuid::from_u128(0xC3);
        seed_folder_item(&db, aggregate, BaseItemKind::AggregateFolder, "root", None).await;
        seed_folder_item(&db, physical, BaseItemKind::Folder, "a2", Some(aggregate)).await;
        crate::test_support::set_item_path(&db, physical, "/media/a2").await;
        seed_child_item(&db, adopted, BaseItemKind::Movie, "Adopted", physical).await;
        crate::test_support::set_item_path(&db, adopted, "/media/a2/Adopted.mkv").await;
        seed_named_item(&db, extra, BaseItemKind::Trailer, "Trailer").await;
        let mut extra_row = fetch_item(&db, extra).await;
        extra_row.owner_id = Some(guid_to_db(adopted));
        extra_row.path = Some("/media/a2/Adopted-trailer.mkv".to_owned());
        save_item(&db, &extra_row).await;
        let boxset = Uuid::from_u128(0xD0);
        seed_named_item(&db, boxset, BaseItemKind::BoxSet, "Saga").await;
        let playlist = Uuid::from_u128(0xE0);
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "Mix").await;

        let nobody = Uuid::from_u128(0x101);
        let deleter = Uuid::from_u128(0x102);
        let granted = Uuid::from_u128(0x103);
        let admin = Uuid::from_u128(0x104);
        let curator = Uuid::from_u128(0x105);
        let mut users = HashMap::new();
        for (user, name) in [
            (nobody, "nobody"),
            (deleter, "deleter"),
            (granted, "granted"),
            (admin, "admin"),
            (curator, "curator"),
        ] {
            users.insert(
                user,
                crate::test_support::seed_named_user(&db, user, name).await,
            );
        }
        let grant = crate::user_data_manager::seed_content_permissions;
        grant(&db, deleter, &[P::EnableContentDeletion], &[]).await;
        grant(&db, granted, &[], &[library_a]).await;
        grant(&db, admin, &[P::IsAdministrator], &[]).await;
        grant(&db, curator, &[P::EnableCollectionManagement], &[]).await;
        crate::item_data::seed_playlist_owner(&db, playlist, granted).await;

        let (svc, _tmp) = service_with_real_permissions(&db).await;
        let items = [movie_a, movie_b, adopted, extra, boxset, playlist];
        //                       movie_a movie_b adopted extra  boxset playlist
        let expected: [(Uuid, [bool; 6]); 5] = [
            (nobody, [false, false, false, false, false, false]),
            (deleter, [true, true, true, true, false, false]),
            (granted, [true, false, true, true, false, true]),
            (admin, [false, false, false, false, true, true]),
            (curator, [false, false, false, false, true, false]),
        ];
        let options = DtoOptions {
            fields: vec![ItemFields::CanDelete],
            ..DtoOptions::default()
        };
        let mut rows = Vec::new();
        for id in items {
            rows.push(fetch_item(&db, id).await);
        }
        for (user_id, want) in expected {
            let user = &users[&user_id];
            let page = svc
                .get_base_item_dtos(&rows, &options, Some(user), None, true)
                .await
                .expect("page");
            for ((row, dto), want) in rows.iter().zip(&page).zip(want) {
                let single = svc
                    .get_base_item_dto(row, &options, Some(user), None)
                    .await
                    .expect("dto");
                let asked = svc.can_delete(row, user).await.expect("can delete");
                let what = format!("user {}, item {:?}", user.username, row.name);
                assert_eq!(asked, want, "{what}: DtoService::can_delete");
                assert_eq!(single.can_delete, Some(want), "{what}: single DTO");
                let on_a_page = want || row.id == guid_to_db(playlist);
                assert_eq!(dto.can_delete, Some(on_a_page), "{what}: page DTO");
            }
        }
    }

    /// `collection_folder_locations` takes each library's locations from the cached set, with no
    /// parse and in their stored form, which `protected_paths` expands itself. With none cached
    /// it reads and parses the rows (gl-1060).
    #[tokio::test]
    async fn collection_folders_take_their_stored_locations_from_the_cached_set() {
        use crate::item_data::physical_location_parses;
        let db = test_db().await;
        db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
        let library = Uuid::from_u128(0xC0);
        crate::test_support::seed_item_with_data(
            &db,
            library,
            BaseItemKind::CollectionFolder,
            "Movies",
            r#"{"PhysicalLocationsList":["%MetadataPath%/films","/media/films"]}"#,
        )
        .await;
        let root = tempfile::tempdir().expect("tmp");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc = service(db.clone())
            .with_virtual_paths(VirtualPathExpander::from_paths(Arc::clone(&paths)));
        let stored = ["%MetadataPath%/films", "/media/films"];

        let parses = physical_location_parses();
        let read = svc.collection_folder_locations().await.expect("read");
        assert_eq!(physical_location_parses() - parses, 1, "nothing cached");
        assert_eq!(read[0].physical_locations, stored);

        let _ = crate::item_visibility::ItemVisibility::new(
            db.clone(),
            crate::test_support::item_repository_over(db.clone()),
            Arc::new(crate::localization_manager::LocalizationManager::new("US")),
            "/data".to_owned(),
        )
        .rating_libraries()
        .await
        .expect("libraries");
        assert!(db.cached_libraries().is_some(), "the set is cached");

        let parses = physical_location_parses();
        let cached = svc.collection_folder_locations().await.expect("cached");
        assert_eq!(physical_location_parses() - parses, 0, "the set's lists");
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].id, library);
        assert_eq!(cached[0].path, read[0].path);
        assert_eq!(cached[0].physical_locations, stored);

        let protected = svc.protected_paths().await.expect("protected");
        assert_eq!(physical_location_parses() - parses, 0, "the set's lists");
        for location in [
            "%MetadataPath%/films".to_owned(),
            format!("{metadata}/films"),
            "/media/films".to_owned(),
        ] {
            assert!(protected.covers(&location), "{location}");
        }
    }

    /// A library's own folder (its location `Folder`, or 1.3.x's phantom
    /// album at the music library's root) is never `CanDelete`, even for an
    /// administrator allowed to delete everywhere; a folder inside it is.
    #[tokio::test]
    async fn a_library_folder_is_never_deletable_in_the_dto() {
        let db = test_db().await;
        let (library, root, location, inside) = (
            Uuid::from_u128(0xC0),
            Uuid::from_u128(0xC1),
            Uuid::from_u128(0xC2),
            Uuid::from_u128(0xC3),
        );
        crate::test_support::seed_item_with_data(
            &db,
            library,
            BaseItemKind::CollectionFolder,
            "Music",
            r#"{"PhysicalLocationsList":["/media/music"]}"#,
        )
        .await;
        seed_folder_item(&db, root, BaseItemKind::AggregateFolder, "root", None).await;
        seed_folder_item(&db, location, BaseItemKind::MusicAlbum, "music", Some(root)).await;
        crate::test_support::set_item_path(&db, location, "/media/music/").await;
        seed_folder_item(
            &db,
            inside,
            BaseItemKind::MusicAlbum,
            "Album",
            Some(location),
        )
        .await;
        crate::test_support::set_item_path(&db, inside, "/media/music/Artist/Album").await;
        let user = Uuid::from_u128(0x202);
        let entity = crate::test_support::seed_named_user(&db, user, "deleter").await;
        crate::user_data_manager::seed_content_permissions(
            &db,
            user,
            &[
                ferrofin_db::enums::PermissionKind::IsAdministrator,
                ferrofin_db::enums::PermissionKind::EnableContentDeletion,
            ],
            &[],
        )
        .await;
        let (svc, _tmp) = service_with_real_permissions(&db).await;
        assert!(
            !svc.can_delete(&fetch_item(&db, location).await, &entity)
                .await
                .expect("can delete")
        );
        assert!(
            svc.can_delete(&fetch_item(&db, inside).await, &entity)
                .await
                .expect("can delete")
        );
    }

    /// A `ParentId` cycle ends the library walk at its depth cap: no library
    /// is found, so a per-library grant does not allow the delete — and the
    /// walk returns instead of spinning.
    #[tokio::test]
    async fn a_parent_cycle_grants_no_library() {
        let db = test_db().await;
        let (first, second, movie) = (
            Uuid::from_u128(0xF1),
            Uuid::from_u128(0xF2),
            Uuid::from_u128(0xF3),
        );
        seed_folder_item(&db, first, BaseItemKind::Folder, "one", None).await;
        seed_folder_item(&db, second, BaseItemKind::Folder, "two", Some(first)).await;
        let mut row = fetch_item(&db, first).await;
        row.parent_id = Some(guid_to_db(second));
        save_item(&db, &row).await;
        seed_child_item(&db, movie, BaseItemKind::Movie, "Loop", first).await;
        crate::test_support::set_item_path(&db, movie, "/media/loop/Loop.mkv").await;
        let user = Uuid::from_u128(0x201);
        let entity = crate::test_support::seed_named_user(&db, user, "granted").await;
        crate::user_data_manager::seed_content_permissions(&db, user, &[], &[first]).await;
        let (svc, _tmp) = service_with_real_permissions(&db).await;
        let item = fetch_item(&db, movie).await;
        assert!(!svc.can_delete(&item, &entity).await.expect("can delete"));
    }

    /// `IHasCollectionType.CollectionType` binds from `Data` as Jellyfin binds
    /// it: a padded name and a number set the field, as they do upstream.
    #[rstest::rstest]
    #[case(
        BaseItemKind::CollectionFolder,
        r#"{"CollectionType":" Movies "}"#,
        Some(CollectionType::movies)
    )]
    #[case(
        BaseItemKind::CollectionFolder,
        r#"{"CollectionType":2}"#,
        Some(CollectionType::tvshows)
    )]
    #[case(BaseItemKind::CollectionFolder, r#"{"CollectionType":"mixed"}"#, None)]
    #[case(
        BaseItemKind::UserView,
        r#"{"ViewType":11}"#,
        Some(CollectionType::playlists)
    )]
    #[case(
        BaseItemKind::UserView,
        r#"{"ViewType":"MovieResume"}"#,
        Some(CollectionType::Movieresume)
    )]
    #[case(BaseItemKind::UserView, r#"{"CollectionType":"movies"}"#, None)]
    #[case(BaseItemKind::Folder, r#"{"CollectionType":"movies"}"#, None)]
    fn collection_type_binds_from_data(
        #[case] kind: BaseItemKind,
        #[case] data: &str,
        #[case] expected: Option<CollectionType>,
    ) {
        let item = BaseItemEntity {
            data: Some(data.to_owned()),
            ..BaseItemEntity::default()
        };
        assert_eq!(collection_type_of(&item, kind), expected);
    }

    /// The playlists view is found by the same binding: a numeric `ViewType`
    /// (`11`) is the playlists view too.
    #[rstest::rstest]
    #[case(
        r#"{"ViewType":"Playlists","DisplayParentId":"00000000000000000000000000000abc"}"#,
        true
    )]
    #[case(
        r#"{"ViewType":11,"DisplayParentId":"00000000000000000000000000000abc"}"#,
        true
    )]
    #[case(
        r#"{"ViewType":"movies","DisplayParentId":"00000000000000000000000000000abc"}"#,
        false
    )]
    fn playlists_view_is_found_by_its_bound_view_type(#[case] data: &str, #[case] found: bool) {
        let item = BaseItemEntity {
            data: Some(data.to_owned()),
            ..BaseItemEntity::default()
        };
        assert_eq!(
            playlists_view_display_parent(&item),
            found.then_some(Uuid::from_u128(0xabc))
        );
    }

    /// Side by side only where a read is a round trip and the pool has
    /// connections to spare: a busy pool is left to the other requests.
    #[rstest::rstest]
    #[case::sqlite(sql::Backend::Sqlite, 32, 1)]
    #[case::busy(sql::Backend::Postgres, 0, 1)]
    #[case::one_idle(sql::Backend::Postgres, 1, 1)]
    #[case::two_idle(sql::Backend::Postgres, 2, 2)]
    #[case::idle(sql::Backend::Postgres, 32, READS_AT_ONCE)]
    fn a_page_reads_side_by_side_only_on_idle_connections(
        #[case] backend: sql::Backend,
        #[case] idle: usize,
        #[case] at_once: usize,
    ) {
        assert_eq!(reads_at_once(backend, idle), at_once);
    }

    /// A service whose extra counts wait, with what lets them go and the
    /// chapters it records.
    async fn page_with_held_extras() -> (
        FerrofinDtoService,
        BaseItemEntity,
        Arc<HeldRead>,
        Arc<RecordingChapters>,
    ) {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_named_item(&db, id, BaseItemKind::Movie, "M").await;
        let movie = fetch_item(&db, id).await;
        let hold = Arc::new(HeldRead {
            asked: false.into(),
            go: tokio::sync::Semaphore::new(0),
        });
        let chapters = Arc::new(RecordingChapters::default());
        let mut svc = service_with_counts(
            db,
            FakeCounts {
                hold_extras: Some(Arc::clone(&hold)),
                ..FakeCounts::default()
            },
        );
        svc.chapters = Arc::clone(&chapters) as Arc<dyn ChapterManager>;
        (svc, movie, hold, chapters)
    }

    /// Side by side, a read that takes long holds up only the reads that need
    /// its result: the chapters come while the extra counts are still out, and
    /// the page is complete once those are in (gl-2331). A client that hangs
    /// up ends the reads still out: the held one never takes its permit.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_held_read_does_not_hold_up_an_independent_one(#[values(false, true)] hang_up: bool) {
        let (svc, movie, hold, chapters) = page_with_held_extras().await;
        let (items, options) = ([movie], DtoOptions::default());
        let mut page =
            Box::pin(svc.prefetch(&items, &options, None, None, RowRead::ById, READS_AT_ONCE));
        let chapters_read = async {
            while chapters.batches.lock().expect("batches").is_empty() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut page => panic!("the page is complete without its extra counts"),
                () = chapters_read => {}
            }
        })
        .await
        .expect("the chapters waited for the extra counts");
        if hang_up {
            drop(page);
            hold.go.add_permits(1);
            // A few turns, in which a read left running would take the permit.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(hold.go.available_permits(), 1, "a read outlived its page");
        } else {
            hold.go.add_permits(1);
            page.await.expect("page");
            assert_eq!(hold.go.available_permits(), 0, "the held read was let go");
        }
    }

    /// On a busy pool the chains follow one another: while the extra counts
    /// are out, the page asks for nothing that comes after them.
    #[tokio::test]
    async fn on_a_busy_pool_a_page_reads_in_turn() {
        let (svc, movie, hold, chapters) = page_with_held_extras().await;
        let (items, options) = ([movie], DtoOptions::default());
        let mut page = Box::pin(svc.prefetch(&items, &options, None, None, RowRead::ById, 1));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut page => panic!("the page is complete without its extra counts"),
                () = hold.asked() => {}
            }
        })
        .await
        .expect("the page asks for its extra counts");
        // Time for a read that does not wait for them to be asked for.
        let while_held = std::time::Duration::from_millis(100);
        assert!(tokio::time::timeout(while_held, &mut page).await.is_err());
        assert!(chapters.batches.lock().expect("batches").is_empty());
        hold.go.add_permits(1);
        page.await.expect("page");
        assert_eq!(chapters.batches.lock().expect("batches").len(), 1);
    }

    /// Side by side, a read that fails ends the page with its error at once,
    /// without waiting for the reads still out.
    #[tokio::test]
    async fn a_failed_read_ends_the_page_with_its_error() {
        let (mut svc, movie, hold, _) = page_with_held_extras().await;
        svc.chapters = Arc::new(RecordingChapters {
            fails_after: Some(hold),
            ..RecordingChapters::default()
        });
        let (items, options) = ([movie], DtoOptions::default());
        let page = Box::pin(svc.prefetch(&items, &options, None, None, RowRead::ById, 2));
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), page)
            .await
            .expect("the error waited for the extra counts")
            .err()
            .expect("the chapters fail");
        assert!(
            error.to_string().contains("chapters unavailable"),
            "{error}"
        );
    }

    /// The folders a page's batch leaves out are counted `at_once` at a time,
    /// each once however often the page lists it, and each gets its numbers.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_page_counts_the_folders_left_out_a_few_at_a_time(
        #[values(1, READS_AT_ONCE)] at_once: usize,
    ) {
        let db = test_db().await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let mut rows = Vec::new();
        for n in 0..10_u128 {
            let id = Uuid::from_u128(0x2331_0000 + n);
            seed_folder_item(&db, id, BaseItemKind::Season, &format!("Season {n}"), None).await;
            rows.push(fetch_item(&db, id).await);
        }
        rows.push(rows[0].clone());
        // 0/0: the batch reports none of them, as the real service does.
        let counts = FakeCounts {
            played: 0,
            total: 0,
            ..FakeCounts::default()
        };
        let counting = Arc::clone(&counts.counting);
        let svc = service_with_counts(db, counts);
        let options = DtoOptions::default();
        let page =
            Box::pin(svc.prefetch(&rows, &options, Some(&user), None, RowRead::List, at_once))
                .await
                .expect("page");
        let mut counted: Vec<Uuid> = page.played_counts.into_keys().collect();
        counted.sort_unstable();
        assert_eq!(counted, rows[..10].iter().map(row_id).collect::<Vec<_>>());
        assert_eq!(
            *counting.lock().expect("counting"),
            Counting {
                now: 0,
                most: at_once,
                total: 10
            }
        );
    }

    /// Many pages at once, each reading side by side, on a pool of one reader
    /// (two on PostgreSQL): every page is answered, so none waits for a
    /// connection another of its reads holds. And the pool serves its waiters
    /// in turn, so a read of another request waits for the reads queued before
    /// it, not for the pages.
    #[tokio::test]
    async fn pages_at_once_on_a_small_pool_answer_and_let_other_reads_through() {
        let db = test_db().await;
        let (series, season, episode) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_folder_item(&db, series, BaseItemKind::Series, "Show", None).await;
        seed_folder_item(&db, season, BaseItemKind::Season, "Season 1", Some(series)).await;
        seed_child_item(&db, episode, BaseItemKind::Episode, "Pilot", season).await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let episode = [fetch_item(&db, episode).await];
        let (mut svc, _tmp) = service_with_real_permissions(&db).await;
        svc.item_counts = Arc::new(crate::FerrofinItemCountService::new(db.clone()));
        let options = DtoOptions::default();

        let answered = std::cell::Cell::new(0);
        let mut pages = std::pin::pin!(futures_util::future::join_all((0..20).map(|_| async {
            let read = RowRead::ById;
            let page = svc.prefetch(&episode, &options, Some(&user), None, read, READS_AT_ONCE);
            let page = Box::pin(page).await;
            answered.set(answered.get() + 1);
            page
        })));
        // The pages queue their first reads, then the other request its own.
        assert!(futures_util::poll!(&mut pages).is_pending());
        let bounded = std::time::Duration::from_secs(30);
        tokio::time::timeout(bounded, async {
            tokio::select! {
                biased;
                _ = &mut pages => panic!("the other read waited for every page"),
                counts = db.item_counts_by_type() => {
                    counts.expect("other read");
                }
            }
        })
        .await
        .expect("the other read is served");
        assert_eq!(answered.get(), 0, "it waited for whole pages");
        for page in tokio::time::timeout(bounded, pages).await.expect("answers") {
            assert_eq!(page.expect("page").user_data.len(), 1);
        }
    }
}
