//! Port of `MediaBrowser.Controller.Entities.InternalItemsQuery` — the central,
//! ~140-field query struct the library/persistence layer filters items with.

use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::{BaseItemKind, CollectionType, MediaType, UnratedItem};
use ferrofin_model::dto::SortOrder;
use ferrofin_model::entities::{ExtraType, ImageType, SeriesStatus, TrailerType, VideoType};
use ferrofin_model::entities_media::ParentalRatingScore;
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_model::querying::ItemFilter;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use uuid::Uuid;

use super::DtoOptions;

/// Where an item's data originates. Local minimal port of
/// `Jellyfin.Data.Enums.SourceType`, which is **not yet present in
/// `ferrofin-model`** (see the port report's belongs-in-model flags). Declared
/// here so [`InternalItemsQuery::source_types`] can be typed faithfully; move to
/// `ferrofin-model` if it becomes a wire type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SourceType {
    /// A normal library item.
    #[default]
    Library,
    /// A channel-provided item.
    Channel,
    /// A Live TV item.
    LiveTv,
}

/// The once-resolved roots for an internal descendant query.
///
/// Leaf IDs stay in the database sub-select; these vectors contain only the
/// seed and folders discovered by the pinned linked-root traversal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescendantQueryRoots {
    /// The logical descendant criterion this snapshot resolves.
    pub parent_id: Uuid,
    /// Roots whose direct ancestor closure plus one seam hop contributes rows.
    pub closure_roots: Vec<Uuid>,
    /// Roots whose linked children contribute rows, across every child kind.
    pub link_roots: Vec<Uuid>,
}

/// What an unscoped query of one user's is scoped to: the top parents of the
/// views the user can see (`AddUserToQuery`), as a read of the same request
/// resolved them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserLibraries {
    /// The user they were resolved for.
    pub user_id: Uuid,
    /// The top parents: never empty, a user who can see nothing has the
    /// placeholder id, which matches no row.
    pub top_parent_ids: Vec<Uuid>,
}

/// The options [`InternalItemsQuery::default`] starts from, built once: every
/// default query shares them instead of building the all-fields list again.
static DEFAULT_DTO_OPTIONS: LazyLock<Arc<DtoOptions>> =
    LazyLock::new(|| Arc::new(DtoOptions::default()));

/// The central item query. Every field is an optional filter, a pagination/sort
/// control, or DTO/user context; an empty query matches everything.
///
/// Mirrors C# `InternalItemsQuery`. Faithfulness notes:
/// - identity fields use [`Uuid`] (C# `Guid`); `Guid.Empty` ⇒ [`Uuid::nil`];
/// - the C# `User` domain property becomes an [`Option`]`<`[`UserEntity`]`>`
///   plus a cached [`user_id`](Self::user_id);
/// - the C# `Parent`/`BaseItem` setter is replaced by
///   [`set_parent`](Self::set_parent), which takes the id and kind directly;
/// - [`Default`] reproduces the C# constructor exactly (not `#[derive]`d),
///   including the `true` defaults for `enable_total_record_count`,
///   `group_by_presentation_unique_key`, and the all-fields [`DtoOptions`].
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct InternalItemsQuery {
    // --- pagination / recursion / user context ---
    /// Whether the query recurses into child folders.
    pub recursive: bool,
    /// The index of the first result to return.
    pub start_index: Option<i32>,
    /// The maximum number of results to return.
    pub limit: Option<i32>,
    /// The user the query is scoped to.
    ///
    /// Shared, not owned: the resolve chain copies the query two to three
    /// times per browse, and each copy takes a refcount instead of a copy of
    /// every column.
    pub user: Option<Arc<UserEntity>>,
    /// Whether repository resolution has loaded the user content preferences.
    pub user_preferences_loaded: bool,
    /// Whether any library, parental rating or tag rule hides content from
    /// [`user`](Self::user) (C# `UserHasContentRestrictions`). Like the tag and
    /// unrated restrictions it reads preferences and permissions, so repository
    /// resolution sets it alongside them.
    pub user_has_content_restrictions: bool,

    // --- boolean tri-state filters ---
    /// Restrict to folders / non-folders.
    pub is_folder: Option<bool>,
    /// Restrict to favourited items.
    pub is_favorite: Option<bool>,
    /// Restrict to favourited-or-liked items.
    pub is_favorite_or_liked: Option<bool>,
    /// Restrict to liked / disliked items.
    pub is_liked: Option<bool>,
    /// Restrict to played / unplayed items.
    pub is_played: Option<bool>,
    /// Restrict to resumable items.
    pub is_resumable: Option<bool>,
    /// Whether by-name items are included.
    pub include_items_by_name: Option<bool>,

    // --- type / tag / genre sets ---
    /// Restrict to these media types.
    pub media_types: Vec<MediaType>,
    /// Restrict to these item kinds.
    pub include_item_types: Vec<BaseItemKind>,
    /// Exclude these item kinds.
    pub exclude_item_types: Vec<BaseItemKind>,
    /// Exclude items bearing any of these tags.
    pub exclude_tags: Vec<String>,
    /// Exclude items inheriting any of these tags.
    pub exclude_inherited_tags: Vec<String>,
    /// Include only items inheriting one of these tags.
    pub include_inherited_tags: Vec<String>,
    /// Restrict to these genres (by name).
    pub genres: Vec<String>,

    /// Restrict to special seasons.
    pub is_special_season: Option<bool>,
    /// Restrict to missing items.
    pub is_missing: Option<bool>,
    /// Restrict to unaired items.
    pub is_unaired: Option<bool>,
    /// Whether box-set members are collapsed into their box set.
    pub collapse_box_set_items: Option<bool>,
    /// Item kinds collapsed into box sets; empty = all kinds.
    pub collapse_box_set_item_types: Vec<BaseItemKind>,

    // --- name range filters ---
    /// Lower bound (starts-with-or-greater) for the name.
    pub name_starts_with_or_greater: Option<String>,
    /// Prefix the name must start with.
    pub name_starts_with: Option<String>,
    /// Upper bound (exclusive) for the name.
    pub name_less_than: Option<String>,
    /// Substring the name must contain.
    pub name_contains: Option<String>,
    /// Lower bound for the sort name.
    pub min_sort_name: Option<String>,
    /// Exact presentation unique key.
    pub presentation_unique_key: Option<String>,
    /// Exact filesystem path.
    pub path: Option<String>,
    /// Exact name.
    pub name: Option<String>,
    /// Exact names (cleaned), matched as a set — the batch form of [`Self::name`]
    /// used to resolve many by-name items (people, years) in one query.
    pub names: Vec<String>,

    // --- person / id sets ---
    /// Restrict to items featuring this person (by name).
    pub person: Option<String>,
    /// Restrict to items featuring these people (by id).
    pub person_ids: Vec<Uuid>,
    /// Restrict to these item ids.
    pub item_ids: Vec<Uuid>,
    /// Restrict to items owned by these owners.
    pub owner_ids: Vec<Uuid>,
    /// Restrict to these extra types.
    pub extra_types: Vec<ExtraType>,
    /// Exclude these item ids.
    pub exclude_item_ids: Vec<Uuid>,
    /// Return items adjacent to this one (for prev/next navigation).
    pub adjacent_to: Option<Uuid>,
    /// Restrict to these person types.
    pub person_types: Vec<String>,

    // --- media-attribute tri-state filters ---
    /// Restrict to 3D / non-3D items.
    pub is_3d: Option<bool>,
    /// Restrict to HD items.
    pub is_hd: Option<bool>,
    /// Restrict to (un)locked items.
    pub is_locked: Option<bool>,
    /// Restrict to placeholder items (an offline disc stub), or exclude them;
    /// a folder counts as one when an item below it or linked to it is.
    pub is_place_holder: Option<bool>,

    // --- provider-id presence filters ---
    /// Restrict to items with an IMDb id.
    pub has_imdb_id: Option<bool>,
    /// Restrict to items with an overview.
    pub has_overview: Option<bool>,
    /// Restrict to items with a TMDb id.
    pub has_tmdb_id: Option<bool>,
    /// Restrict to items with (or without) an official rating; a folder
    /// counts as rated when an item below it or linked to it is.
    pub has_official_rating: Option<bool>,
    /// Restrict to items with a TVDB id.
    pub has_tvdb_id: Option<bool>,
    /// Restrict to items whose external provider ids match *any* of these
    /// `(provider-key, value)` pairs (case-insensitive on both key and value).
    ///
    /// Port of Jellyfin's `InternalItemsQuery.AnyProviderIdEquals`: the
    /// filesystem-monitor webhooks (`/Library/Movies/*`, `/Library/Series/*`)
    /// select the items to report by exact provider-id value, which C# does with
    /// an in-memory `GetProviderId(...)` comparison; here it is pushed into the
    /// query as an `EXISTS` over `BaseItemProviders` so the DB does the matching.
    pub any_provider_id_equals: Vec<(String, String)>,
    /// Restrict to items with a theme song.
    pub has_theme_song: Option<bool>,
    /// Restrict to items with a theme video.
    pub has_theme_video: Option<bool>,
    /// Restrict to items with subtitles.
    pub has_subtitles: Option<bool>,
    /// Restrict to items with a special feature.
    pub has_special_feature: Option<bool>,
    /// Restrict to items with a trailer.
    pub has_trailer: Option<bool>,
    /// Restrict to items with a parental rating.
    pub has_parental_rating: Option<bool>,

    // --- studio / genre / image id sets ---
    /// Restrict to these studios (by id).
    pub studio_ids: Vec<Uuid>,
    /// Restrict to these genres (by id).
    pub genre_ids: Vec<Uuid>,
    /// Restrict to items bearing these image types.
    pub image_types: Vec<ImageType>,
    /// Restrict to these video types.
    pub video_types: Vec<VideoType>,
    /// The unrated-item kinds blocked for the scoped user.
    pub block_unrated_items: Vec<UnratedItem>,
    /// Restrict to these production years.
    pub years: Vec<i32>,
    /// Restrict to items bearing these tags.
    pub tags: Vec<String>,
    /// Restrict to these official ratings.
    pub official_ratings: Vec<String>,

    // --- date range filters ---
    /// Earliest premiere date.
    pub min_premiere_date: Option<DateTime<Utc>>,
    /// Latest premiere date.
    pub max_premiere_date: Option<DateTime<Utc>>,
    /// Earliest start date.
    pub min_start_date: Option<DateTime<Utc>>,
    /// Latest start date.
    pub max_start_date: Option<DateTime<Utc>>,
    /// Earliest end date.
    pub min_end_date: Option<DateTime<Utc>>,
    /// Latest end date.
    pub max_end_date: Option<DateTime<Utc>>,

    // --- program-kind tri-state filters ---
    /// Restrict to currently-airing items.
    pub is_airing: Option<bool>,
    /// Restrict to movies.
    pub is_movie: Option<bool>,
    /// Restrict to sports.
    pub is_sports: Option<bool>,
    /// Restrict to kids content.
    pub is_kids: Option<bool>,
    /// Restrict to news.
    pub is_news: Option<bool>,
    /// Restrict to series.
    pub is_series: Option<bool>,

    // --- index / rating numeric filters ---
    /// Minimum index number.
    pub min_index_number: Option<i32>,
    /// Minimum `(ParentIndexNumber, IndexNumber)` pair.
    pub min_parent_and_index_number: Option<(i32, i32)>,
    /// Restrict to items that aired during this season number.
    pub aired_during_season: Option<i32>,
    /// Minimum critic rating.
    pub min_critic_rating: Option<f64>,
    /// Minimum community rating.
    pub min_community_rating: Option<f64>,
    /// Restrict to these channels.
    pub channel_ids: Vec<Uuid>,
    /// Exact parent index number.
    pub parent_index_number: Option<i32>,
    /// Parent index number to exclude.
    pub parent_index_number_not_equals: Option<i32>,
    /// Exact index number.
    pub index_number: Option<i32>,
    /// Minimum permitted parental rating.
    pub min_parental_rating: Option<ParentalRatingScore>,
    /// Maximum permitted parental rating. With a user, the stricter of this
    /// and the user's own limit applies, so a value here can lower that
    /// limit but never raise it.
    pub max_parental_rating: Option<ParentalRatingScore>,

    // --- structural filters ---
    /// Restrict to items whose parent id no longer exists.
    pub has_dead_parent_id: Option<bool>,
    /// Restrict to virtual items.
    pub is_virtual_item: Option<bool>,
    /// The parent item id (`Guid.Empty` ⇒ nil means unset).
    pub parent_id: Uuid,
    /// When set, a non-recursive `parent_id` browse matches only PHYSICAL children
    /// (`bi.ParentId = parent_id`) and does NOT merge the parent's `LinkedChildren`
    /// members. Used by delete-cascade so removing a box-set/playlist never deletes
    /// the referenced items (linked children are references, not owned children),
    /// and by the `/Items/Filters2` facets, whose `Parent` upstream matches as a
    /// strict `ParentId` equality (`TranslateQuery.cs:320-322`).
    pub physical_children_only: bool,
    /// The physical folders [`Self::parent_id`] stands for, when it names a
    /// Jellyfin `CollectionFolder`.
    ///
    /// **Derived, not set by callers** — the item repository fills it in from
    /// `parent_id` before building the statement, and leaving it empty is
    /// always correct. A Jellyfin `CollectionFolder` is virtual: nothing points
    /// at it with `ParentId`, so a plain equality finds nothing and the
    /// browse's children have to be matched against the library's physical
    /// folders instead. Empty on a Ferrofin-written database, where items hang
    /// off the collection folder directly.
    pub parent_physical_folder_ids: Vec<Uuid>,
    /// The `AggregateFolder` whose plug-in folders count as children of
    /// [`Self::parent_id`].
    ///
    /// **Derived, not set by callers** — the item repository fills it in when
    /// `parent_id` names the `UserRootFolder`. Port of
    /// `UserRootFolder.GetEligibleChildrenForRecursiveChildren`
    /// (UserRootFolder.cs:96-102), which concatenates
    /// `LibraryManager.RootFolder.VirtualChildren` onto its own children:
    /// `LibraryManager.CreateRootFolder` parents the playlists folder to the
    /// **aggregate** and registers it as a virtual child, so the user root
    /// lists a row that does not carry its id as `ParentId`.
    pub virtual_child_parent_id: Option<Uuid>,
    /// The caller is `GET /Items` in the shape that C# answers with
    /// `Folder.GetChildren`, not with a query.
    ///
    /// Port of `ItemsController.GetItems`' branch condition
    /// (ItemsController.cs:307-528): when the request is **not** recursive, names
    /// **no** `ids`, and its resolved parent **is** the `UserRootFolder` — which
    /// `LibraryManager.GetParentItem(parentId, userId)` also returns for an
    /// ABSENT `parentId` — upstream skips the whole `InternalItemsQuery` it
    /// otherwise builds and returns
    /// `new QueryResult<BaseItem>(folder.GetChildren(user, true))`.
    ///
    /// That branch applies no sort, no paging and none of the request's filters,
    /// and its children are the user root's own rows with the `AggregateFolder`'s
    /// virtual children APPENDED (`list.AddRange`, UserRootFolder.cs:96-102) —
    /// measured on 10.11.8: `sortBy=SortName&sortOrder=Descending`,
    /// `sortBy=DateCreated`, `limit=2&startIndex=1` and `includeItemTypes=Movie`
    /// all return the identical seven rows in the identical order, Playlists last.
    ///
    /// Set only by the `GET /Items` handler (the controller owns this branch);
    /// the repository ignores it unless the parent really does resolve to the
    /// user root.
    pub user_root_children: bool,
    /// Apply the Folder display policy on an ItemsController browse, and on
    /// the internal query that lists a folder's members for a played mark
    /// (`Folder.MarkPlayed` → `GetItemList` runs the same policy). Other
    /// internal repository queries and latest/resume queries leave this false.
    pub apply_folder_display_options: bool,
    /// The source movie/TV base UserView directly calls Folder.QueryRecursive,
    /// bypassing its parent's Series/Season/Channel GetItemsInternal override.
    /// Derived dispatch context, never a client option.
    pub folder_query_recursive: bool,
    /// Drive a [`recursive`](Self::recursive) [`parent_id`](Self::parent_id)
    /// or an [`ancestor_ids`](Self::ancestor_ids) scope from the parent's own
    /// `AncestorIds` rows, or an [`artist_ids`](Self::artist_ids),
    /// [`album_artist_ids`](Self::album_artist_ids) or
    /// [`contributing_artist_ids`](Self::contributing_artist_ids) one from the
    /// items that credit the artist, reaching `BaseItems` by id, instead of
    /// probing them from every `BaseItems` row or from an index of `Type` or
    /// `IsFolder`. The rows are the same; only the plan differs, and with it
    /// the order of rows an [`order_by`](Self::order_by) ties. Episodes below
    /// [`ancestor_ids`](Self::ancestor_ids) that are sorted by their numbers
    /// and not grouped keep theirs. Without an `order_by`,
    /// rows with the same sort name keep the order they were stored in. For a
    /// caller that reads a small part of the library (a folder's image source,
    /// an album's or an artist's tracks), where the probe reads the whole table
    /// per call. On SQLite, a plain listing of a scope that names few items is
    /// read this way without it, and its ties keep the order they had.
    /// Internal, never a client option.
    pub drive_from_parent_subtree: bool,
    /// The parent item kind, if known.
    pub parent_type: Option<BaseItemKind>,
    /// The parent's row as the caller already read it, through
    /// `ItemRepository::retrieve_item` (its `Path` expanded), so the
    /// repository's scope resolution and the folder display policy work from
    /// it instead of reading the row again: upstream's controller reads the
    /// parent once (`GetParentItem`) and works from the item it holds. Read it with
    /// [`known_parent_row`](Self::known_parent_row), which returns it only
    /// while its id is still [`parent_id`](Self::parent_id); a query that
    /// moves its parent needs no reset.
    pub parent_row: Option<Arc<BaseItemEntity>>,
    /// Restrict to physical and linked descendants of this item.
    /// Internal scope used for recursive BoxSet/Playlist reads; filters and
    /// paging apply to the resulting rows, never to traversal intermediates.
    pub descendant_of_id: Option<Uuid>,
    /// Order the rows by their position in this container's linked children
    /// (`LinkedChildren.SortOrder`) before any other ordering: a box set whose
    /// `DisplayOrder` is `Default` lists its members as they were added.
    /// Internal, set by the library manager, never a client option.
    pub linked_order_of: Option<Uuid>,
    /// Cached internal root resolution for the row and count statements.
    /// Repositories recompute it when its parent differs from DescendantOfId.
    pub descendant_roots: Option<DescendantQueryRoots>,
    /// Restrict to descendants of these ancestors.
    pub ancestor_ids: Vec<Uuid>,
    /// Restrict to items whose linked children descend from these ancestors.
    pub linked_child_ancestor_ids: Vec<Uuid>,
    /// Restrict to items under these top-level parents.
    pub top_parent_ids: Vec<Uuid>,
    /// The preset library views to include. Upstream's `UserRootFolder`
    /// copies them into a `UserViewQuery`, but nothing sets them on a query,
    /// so they are always empty; the `/UserViews` presets travel on
    /// [`UserViewQuery`](crate::options::UserViewQuery).
    pub preset_views: Vec<Option<CollectionType>>,
    /// Restrict to these trailer types.
    pub trailer_types: Vec<TrailerType>,
    /// Restrict to these source types.
    pub source_types: Vec<SourceType>,
    /// Restrict to these series statuses.
    pub series_statuses: Vec<SeriesStatus>,
    /// Exact external series id.
    pub external_series_id: Option<String>,
    /// Exact external id.
    pub external_id: Option<String>,

    // --- artist / album id sets ---
    /// Restrict to these albums.
    pub album_ids: Vec<Uuid>,
    /// Restrict to these artists.
    pub artist_ids: Vec<Uuid>,
    /// Exclude these artists.
    pub exclude_artist_ids: Vec<Uuid>,
    /// Presentation-unique-key of a required ancestor.
    pub ancestor_with_presentation_unique_key: Option<String>,
    /// Presentation-unique-key of a required series.
    pub series_presentation_unique_key: Option<String>,

    // --- grouping / bookkeeping toggles ---
    /// Whether results are grouped by presentation unique key.
    pub group_by_presentation_unique_key: bool,
    /// Whether results are grouped by series presentation unique key.
    pub group_by_series_presentation_unique_key: bool,
    /// Whether a total record count is computed (defaults `true`). What a
    /// path answers without one is upstream's: the page's length from the
    /// repository's own query (`GetItems`), `0` from `QueryWithPostFiltering`
    /// and the by-name listings, and every row still from the listings
    /// upstream pages with `SortAndPage`.
    pub enable_total_record_count: bool,
    /// Whether the query is forced to run directly against the store.
    pub force_direct: bool,
    /// Whether the caller evaluates each playlist's visibility itself, so the
    /// repository leaves the playlists the user cannot see in the rows. Every
    /// other query with a user has them excluded in its SQL (gl-831).
    pub checks_playlist_visibility: bool,
    /// Whether every row [`Self::search_term`] can still match is virtual,
    /// because the search providers looked for the others and found none
    /// ([`SearchResults::none_match`](crate::library::SearchResults::none_match)).
    /// The repository may then read the virtual rows alone (gl-2240).
    pub search_only_virtual: bool,
    /// The user's libraries as the search providers resolved them for this
    /// request ([`SearchResults::user_libraries`](crate::library::SearchResults::user_libraries)),
    /// so the search the repository runs after them does not resolve them
    /// again. Read it with [`known_user_libraries`](Self::known_user_libraries),
    /// which returns it only while the query's user is the one it was resolved
    /// for. The repository takes it as the user's whole scope without a check
    /// of its own: set it only from that answer, never from a request.
    pub user_libraries: Option<Arc<UserLibraries>>,
    /// Provider ids to exclude (name → value).
    pub exclude_provider_ids: Option<HashMap<String, String>>,
    /// Whether the caller de-duplicates the rows by metadata key itself: the
    /// list queries then read 4 rows past `limit` for it to drop
    /// (`BaseItemRepository.PrepareFilterQuery`).
    pub enable_group_by_metadata_key: bool,
    /// Restrict to items with chapter images.
    pub has_chapter_images: Option<bool>,
    /// Only the items the "Plugin media analysis" pass has not offered to
    /// this plugin yet: no `FerrofinPluginOfferedItems` row for the item and
    /// plugin (see [`PluginOfferedItemStore`](crate::plugins::PluginOfferedItemStore)).
    /// Ferrofin's own: Jellyfin has no plugin analysis pass.
    pub not_offered_to_plugin: Option<Uuid>,
    /// The sort order.
    pub order_by: Vec<(ItemSortBy, SortOrder)>,

    // --- more date filters ---
    /// Earliest date created.
    pub min_date_created: Option<DateTime<Utc>>,
    /// Earliest date last saved.
    pub min_date_last_saved: Option<DateTime<Utc>>,
    /// Earliest date last saved for the scoped user.
    pub min_date_last_saved_for_user: Option<DateTime<Utc>>,

    /// The DTO field/image toggles used when materializing results.
    ///
    /// Shared like [`user`](Self::user). A caller that changes one copy's
    /// options goes through [`Arc::make_mut`], which leaves the others alone.
    pub dto_options: Arc<DtoOptions>,

    // --- audio/subtitle language absence filters ---
    /// Exclude items that have an audio track with this language.
    pub has_no_audio_track_with_language: Option<String>,
    /// Exclude items that have an internal subtitle track with this language.
    pub has_no_internal_subtitle_track_with_language: Option<String>,
    /// Exclude items that have an external subtitle track with this language.
    pub has_no_external_subtitle_track_with_language: Option<String>,
    /// Exclude items that have any subtitle track with this language.
    pub has_no_subtitle_track_with_language: Option<String>,

    // --- "is dead" by-name filters ---
    /// Restrict to artists with no remaining items.
    pub is_dead_artist: Option<bool>,
    /// Restrict to studios with no remaining items.
    pub is_dead_studio: Option<bool>,
    /// Restrict to genres with no remaining items.
    pub is_dead_genre: Option<bool>,
    /// Restrict to people with no remaining items.
    pub is_dead_person: Option<bool>,
    /// Whether album sub-folders are returned when present.
    pub display_album_folders: Option<bool>,

    // --- provider-id map filters ---
    /// Match items having any of these single provider ids.
    pub has_any_provider_id: Option<HashMap<String, String>>,
    /// Match items having any of these multi-valued provider ids.
    pub has_any_provider_ids: Option<HashMap<String, Vec<String>>>,
    /// Restrict to these album artists.
    pub album_artist_ids: Vec<Uuid>,
    /// Restrict to box sets in these library folders.
    pub box_set_library_folders: Vec<Uuid>,
    /// Restrict to these contributing artists.
    pub contributing_artist_ids: Vec<Uuid>,
    /// Restrict to items that have (not) aired.
    pub has_aired: Option<bool>,
    /// Restrict to items that (do not) have an owner.
    pub has_owner_id: Option<bool>,
    /// Whether owner-scoped items (extra parts, alternates) are included.
    pub include_owned_items: bool,

    // --- resolution filters ---
    /// Restrict to 4K items.
    pub is_4k: Option<bool>,
    /// Maximum height.
    pub max_height: Option<i32>,
    /// Maximum width.
    pub max_width: Option<i32>,
    /// Minimum height.
    pub min_height: Option<i32>,
    /// Minimum width.
    pub min_width: Option<i32>,

    // --- misc ---
    /// A free-text search term, matched by `TranslateQuery`'s `SearchTerm`
    /// predicate (`GetResumeItems`, the by-name lists, a plugin's query, and
    /// `GET /Items` when the search providers find no candidates). The search
    /// providers' own statement (`GET /Items`, `GET /Search/Hints`) matches as
    /// v12.4's `SqlSearchProvider` does, and the query that reads its
    /// candidates back names them by id.
    pub search_term: Option<String>,
    /// A series-timer id filter.
    pub series_timer_id: Option<String>,
    /// Whether deserialization of full items is skipped (id-only results).
    pub skip_deserialization: bool,
    /// Whether extras are included.
    pub include_extras: bool,
    /// Restrict to items with an audio track in one of these languages.
    pub audio_languages: Vec<String>,
    /// Restrict to items with a subtitle track in one of these languages.
    pub subtitle_languages: Vec<String>,
}

impl Default for InternalItemsQuery {
    /// Reproduces the C# `new InternalItemsQuery()` constructor: most fields are
    /// their zero value, but `enable_total_record_count`,
    /// `group_by_presentation_unique_key` are `true`, and `dto_options` is the
    /// all-fields [`DtoOptions::default`].
    #[allow(clippy::too_many_lines)]
    fn default() -> Self {
        Self {
            recursive: false,
            start_index: None,
            limit: None,
            user: None,
            user_preferences_loaded: false,
            user_has_content_restrictions: false,
            is_folder: None,
            is_favorite: None,
            is_favorite_or_liked: None,
            is_liked: None,
            is_played: None,
            is_resumable: None,
            include_items_by_name: None,
            media_types: Vec::new(),
            include_item_types: Vec::new(),
            exclude_item_types: Vec::new(),
            exclude_tags: Vec::new(),
            exclude_inherited_tags: Vec::new(),
            include_inherited_tags: Vec::new(),
            genres: Vec::new(),
            is_special_season: None,
            is_missing: None,
            is_unaired: None,
            collapse_box_set_items: None,
            collapse_box_set_item_types: Vec::new(),
            name_starts_with_or_greater: None,
            name_starts_with: None,
            name_less_than: None,
            name_contains: None,
            min_sort_name: None,
            presentation_unique_key: None,
            path: None,
            name: None,
            names: Vec::new(),
            person: None,
            person_ids: Vec::new(),
            item_ids: Vec::new(),
            owner_ids: Vec::new(),
            extra_types: Vec::new(),
            exclude_item_ids: Vec::new(),
            adjacent_to: None,
            person_types: Vec::new(),
            is_3d: None,
            is_hd: None,
            is_locked: None,
            is_place_holder: None,
            has_imdb_id: None,
            has_overview: None,
            has_tmdb_id: None,
            has_official_rating: None,
            has_tvdb_id: None,
            any_provider_id_equals: Vec::new(),
            has_theme_song: None,
            has_theme_video: None,
            has_subtitles: None,
            has_special_feature: None,
            has_trailer: None,
            has_parental_rating: None,
            studio_ids: Vec::new(),
            genre_ids: Vec::new(),
            image_types: Vec::new(),
            video_types: Vec::new(),
            block_unrated_items: Vec::new(),
            years: Vec::new(),
            tags: Vec::new(),
            official_ratings: Vec::new(),
            min_premiere_date: None,
            max_premiere_date: None,
            min_start_date: None,
            max_start_date: None,
            min_end_date: None,
            max_end_date: None,
            is_airing: None,
            is_movie: None,
            is_sports: None,
            is_kids: None,
            is_news: None,
            is_series: None,
            min_index_number: None,
            min_parent_and_index_number: None,
            aired_during_season: None,
            min_critic_rating: None,
            min_community_rating: None,
            channel_ids: Vec::new(),
            parent_index_number: None,
            parent_index_number_not_equals: None,
            index_number: None,
            min_parental_rating: None,
            max_parental_rating: None,
            has_dead_parent_id: None,
            is_virtual_item: None,
            parent_id: Uuid::nil(),
            physical_children_only: false,
            parent_physical_folder_ids: Vec::new(),
            virtual_child_parent_id: None,
            user_root_children: false,
            apply_folder_display_options: false,
            folder_query_recursive: false,
            drive_from_parent_subtree: false,
            parent_type: None,
            parent_row: None,
            descendant_of_id: None,
            linked_order_of: None,
            descendant_roots: None,
            ancestor_ids: Vec::new(),
            linked_child_ancestor_ids: Vec::new(),
            top_parent_ids: Vec::new(),
            preset_views: Vec::new(),
            trailer_types: Vec::new(),
            source_types: Vec::new(),
            series_statuses: Vec::new(),
            external_series_id: None,
            external_id: None,
            album_ids: Vec::new(),
            artist_ids: Vec::new(),
            exclude_artist_ids: Vec::new(),
            ancestor_with_presentation_unique_key: None,
            series_presentation_unique_key: None,
            group_by_presentation_unique_key: true,
            group_by_series_presentation_unique_key: false,
            enable_total_record_count: true,
            force_direct: false,
            checks_playlist_visibility: false,
            search_only_virtual: false,
            user_libraries: None,
            exclude_provider_ids: None,
            enable_group_by_metadata_key: false,
            has_chapter_images: None,
            not_offered_to_plugin: None,
            order_by: Vec::new(),
            min_date_created: None,
            min_date_last_saved: None,
            min_date_last_saved_for_user: None,
            dto_options: Arc::clone(&DEFAULT_DTO_OPTIONS),
            has_no_audio_track_with_language: None,
            has_no_internal_subtitle_track_with_language: None,
            has_no_external_subtitle_track_with_language: None,
            has_no_subtitle_track_with_language: None,
            is_dead_artist: None,
            is_dead_studio: None,
            is_dead_genre: None,
            is_dead_person: None,
            display_album_folders: None,
            has_any_provider_id: None,
            has_any_provider_ids: None,
            album_artist_ids: Vec::new(),
            box_set_library_folders: Vec::new(),
            contributing_artist_ids: Vec::new(),
            has_aired: None,
            has_owner_id: None,
            include_owned_items: false,
            is_4k: None,
            max_height: None,
            max_width: None,
            min_height: None,
            min_width: None,
            search_term: None,
            series_timer_id: None,
            skip_deserialization: false,
            include_extras: false,
            audio_languages: Vec::new(),
            subtitle_languages: Vec::new(),
        }
    }
}

impl InternalItemsQuery {
    /// Whether the query carries any criterion that narrows the result set (as
    /// opposed to pagination, sorting, DTO options or user context). Mirrors the
    /// C# `HasFilters` computed property.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn has_filters(&self) -> bool {
        !self.include_item_types.is_empty()
            || !self.exclude_item_types.is_empty()
            || !self.genres.is_empty()
            || !self.genre_ids.is_empty()
            || !self.years.is_empty()
            || !self.tags.is_empty()
            || !self.exclude_tags.is_empty()
            || !self.official_ratings.is_empty()
            || !self.studio_ids.is_empty()
            || !self.artist_ids.is_empty()
            || !self.album_artist_ids.is_empty()
            || !self.contributing_artist_ids.is_empty()
            || !self.exclude_artist_ids.is_empty()
            || !self.album_ids.is_empty()
            || !self.person_ids.is_empty()
            || !self.person_types.is_empty()
            || !self.media_types.is_empty()
            || !self.video_types.is_empty()
            || !self.image_types.is_empty()
            || !self.series_statuses.is_empty()
            || !self.item_ids.is_empty()
            || !self.exclude_item_ids.is_empty()
            || !self.audio_languages.is_empty()
            || !self.subtitle_languages.is_empty()
            || !self.linked_child_ancestor_ids.is_empty()
            || !self.ancestor_ids.is_empty()
            || self.descendant_of_id.is_some()
            || self.is_favorite.is_some()
            || self.is_favorite_or_liked.is_some()
            || self.is_liked.is_some()
            || self.is_played.is_some()
            || self.is_resumable.is_some()
            || self.is_folder.is_some()
            || self.is_missing.is_some()
            || self.is_unaired.is_some()
            || self.is_special_season.is_some()
            || self.is_3d.is_some()
            || self.is_hd.is_some()
            || self.is_4k.is_some()
            || self.is_locked.is_some()
            || self.is_place_holder.is_some()
            || self.is_movie.is_some()
            || self.is_sports.is_some()
            || self.is_kids.is_some()
            || self.is_news.is_some()
            || self.is_series.is_some()
            || self.is_airing.is_some()
            || self.is_virtual_item.is_some()
            || self.has_imdb_id.is_some()
            || self.has_tmdb_id.is_some()
            || self.has_tvdb_id.is_some()
            || self.has_overview.is_some()
            || self.has_official_rating.is_some()
            || self.has_parental_rating.is_some()
            || self.has_theme_song.is_some()
            || self.has_theme_video.is_some()
            || self.has_subtitles.is_some()
            || self.has_special_feature.is_some()
            || self.has_trailer.is_some()
            || self.has_chapter_images.is_some()
            || self.not_offered_to_plugin.is_some()
            || self.min_critic_rating.is_some()
            || self.min_community_rating.is_some()
            || self.min_parental_rating.is_some()
            || self.min_index_number.is_some()
            || self.min_parent_and_index_number.is_some()
            || self.index_number.is_some()
            || self.parent_index_number.is_some()
            || self.aired_during_season.is_some()
            || self.min_width.is_some()
            || self.min_height.is_some()
            || self.max_width.is_some()
            || self.max_height.is_some()
            || self.min_premiere_date.is_some()
            || self.max_premiere_date.is_some()
            || self.min_start_date.is_some()
            || self.max_start_date.is_some()
            || self.min_end_date.is_some()
            || self.max_end_date.is_some()
            || self.min_date_created.is_some()
            || self.min_date_last_saved.is_some()
            || self.min_date_last_saved_for_user.is_some()
            || self.adjacent_to.is_some()
            || is_non_empty(self.name_starts_with.as_ref())
            || is_non_empty(self.name_starts_with_or_greater.as_ref())
            || is_non_empty(self.name_less_than.as_ref())
            || is_non_empty(self.name_contains.as_ref())
            || is_non_empty(self.min_sort_name.as_ref())
            || is_non_empty(self.name.as_ref())
            || is_non_empty(self.person.as_ref())
            || is_non_empty(self.search_term.as_ref())
            || is_non_empty(self.path.as_ref())
    }

    /// Applies the user context to the query. Mirrors the parts of C# `SetUser`
    /// that are derivable from the persisted [`UserEntity`]: the maximum
    /// parental rating and the user reference itself.
    ///
    /// The C# method also derives `block_unrated_items`,
    /// `exclude_inherited_tags` and `include_inherited_tags` from the user's
    /// **preferences** (`PreferenceKind.*`). Those rows live in a separate
    /// preferences table, not on [`UserEntity`], so repository query resolution populates
    /// those three fields from a preference lookup before translating SQL, along
    /// with [`user_has_content_restrictions`](Self::user_has_content_restrictions).
    pub fn set_user(&mut self, user: Arc<UserEntity>) {
        self.user_preferences_loaded = false;
        self.user_has_content_restrictions = false;
        self.block_unrated_items.clear();
        self.exclude_inherited_tags.clear();
        self.include_inherited_tags.clear();
        if let Some(max) = user.max_parental_rating_score {
            self.max_parental_rating = Some(ParentalRatingScore::new(
                i32::try_from(max).unwrap_or(i32::MAX),
                user.max_parental_rating_sub_score
                    .map(|s| i32::try_from(s).unwrap_or(i32::MAX)),
            ));
        }
        self.user = Some(user);
    }

    /// The scoped user's id, or [`None`] when unset. Parses the entity's
    /// hyphenated `Guid` string id.
    #[must_use]
    pub fn user_id(&self) -> Option<Uuid> {
        self.user.as_ref().and_then(|u| Uuid::parse_str(&u.id).ok())
    }

    /// Sets the parent from an item id and kind. Replaces the C# `Parent`
    /// setter, which took a whole `BaseItem`; passing [`None`] clears both fields
    /// (C# `Guid.Empty` / `null`).
    pub fn set_parent(&mut self, parent: Option<(Uuid, BaseItemKind)>) {
        if let Some((id, kind)) = parent {
            self.parent_id = id;
            self.parent_type = Some(kind);
        } else {
            self.parent_id = Uuid::nil();
            self.parent_type = None;
        }
    }

    /// The [`parent_row`](Self::parent_row) the caller read, while its id is
    /// still [`parent_id`](Self::parent_id); [`None`] when none was read, or
    /// when the query has since moved to another parent (or to none).
    #[must_use]
    pub fn known_parent_row(&self) -> Option<&Arc<BaseItemEntity>> {
        self.parent_row.as_ref().filter(|row| {
            !self.parent_id.is_nil() && Uuid::parse_str(&row.id) == Ok(self.parent_id)
        })
    }

    /// The top parents of [`user_libraries`](Self::user_libraries), while the
    /// query's [`user`](Self::user) is the one they were resolved for;
    /// [`None`] when none were resolved, or for another user.
    #[must_use]
    pub fn known_user_libraries(&self) -> Option<&[Uuid]> {
        self.user_libraries
            .as_ref()
            .filter(|libraries| self.user_id() == Some(libraries.user_id))
            .map(|libraries| libraries.top_parent_ids.as_slice())
    }

    /// Translates a set of [`ItemFilter`] flags onto the tri-state boolean
    /// fields. Mirrors C# `ApplyFilters`.
    ///
    /// # Errors
    ///
    /// Returns [`ConflictingFilters`] when the set contains a contradictory
    /// pair (folder/not-folder, played/unplayed, likes/dislikes), matching the
    /// C# `ArgumentException`.
    pub fn apply_filters(&mut self, filters: &[ItemFilter]) -> Result<(), ConflictingFilters> {
        let has = |f: ItemFilter| filters.contains(&f);
        for &filter in filters {
            match filter {
                ItemFilter::IsFolder => {
                    if has(ItemFilter::IsNotFolder) {
                        return Err(ConflictingFilters);
                    }
                    self.is_folder = Some(true);
                }
                ItemFilter::IsNotFolder => {
                    if has(ItemFilter::IsFolder) {
                        return Err(ConflictingFilters);
                    }
                    self.is_folder = Some(false);
                }
                ItemFilter::IsUnplayed => {
                    if has(ItemFilter::IsPlayed) {
                        return Err(ConflictingFilters);
                    }
                    self.is_played = Some(false);
                }
                ItemFilter::IsPlayed => {
                    if has(ItemFilter::IsUnplayed) {
                        return Err(ConflictingFilters);
                    }
                    self.is_played = Some(true);
                }
                ItemFilter::IsFavorite => self.is_favorite = Some(true),
                ItemFilter::IsResumable => self.is_resumable = Some(true),
                ItemFilter::Likes => {
                    if has(ItemFilter::Dislikes) {
                        return Err(ConflictingFilters);
                    }
                    self.is_liked = Some(true);
                }
                ItemFilter::Dislikes => {
                    if has(ItemFilter::Likes) {
                        return Err(ConflictingFilters);
                    }
                    self.is_liked = Some(false);
                }
                ItemFilter::IsFavoriteOrLikes => self.is_favorite_or_liked = Some(true),
            }
        }
        Ok(())
    }
}

/// Returns whether an optional string holds a non-empty value. Mirrors the C#
/// `!string.IsNullOrEmpty` guards used throughout `HasFilters`.
fn is_non_empty(value: Option<&String>) -> bool {
    value.is_some_and(|s| !s.is_empty())
}

/// The error returned by [`InternalItemsQuery::apply_filters`] when the supplied
/// filter set contains a contradictory pair. Mirrors the C#
/// `ArgumentException("Conflicting filters")`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("conflicting item filters")]
pub struct ConflictingFilters;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{ConflictingFilters, InternalItemsQuery, SourceType};
    use crate::options::authorization_info::tests::user_with_id;
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::querying::ItemFilter;
    use uuid::Uuid;

    #[test]
    fn default_matches_csharp_constructor() {
        let q = InternalItemsQuery::default();
        assert!(q.enable_total_record_count);
        assert!(q.group_by_presentation_unique_key);
        assert!(!q.group_by_series_presentation_unique_key);
        assert!(!q.skip_deserialization);
        assert_eq!(q.parent_id, Uuid::nil());
        // dto_options defaults to all-fields.
        assert!(
            !q.dto_options.fields.is_empty(),
            "{:?}",
            q.dto_options.fields
        );
        // A fresh query has no narrowing filters.
        assert!(!q.has_filters());
    }

    /// The resolve chain clones the query two to three times per browse: the
    /// user row and the DTO options must come along as shared handles, not as
    /// deep copies of every `String` column and both option lists.
    #[test]
    fn a_query_copy_shares_the_user_and_the_dto_options() {
        let mut q = InternalItemsQuery::default();
        q.set_user(Arc::new(user_with_id(&Uuid::from_u128(7).to_string())));
        let copy = q.clone();
        assert!(Arc::ptr_eq(
            q.user.as_ref().expect("user"),
            copy.user.as_ref().expect("user")
        ));
        assert!(Arc::ptr_eq(&q.dto_options, &copy.dto_options));
        assert_eq!(copy.user_id(), Some(Uuid::from_u128(7)));
    }

    #[test]
    fn source_type_default_is_library() {
        assert_eq!(SourceType::default(), SourceType::Library);
    }

    #[test]
    fn has_filters_detects_a_set_criterion() {
        let mut q = InternalItemsQuery::default();
        q.include_item_types.push(BaseItemKind::Movie);
        assert!(q.has_filters());

        let q2 = InternalItemsQuery {
            name: Some("Blade".into()),
            ..Default::default()
        };
        assert!(q2.has_filters());

        // An empty string is not a filter (matches C# IsNullOrEmpty).
        let q3 = InternalItemsQuery {
            name: Some(String::new()),
            ..Default::default()
        };
        assert!(!q3.has_filters());

        // Nor is a provider-id lookup: C# `HasFilters` leaves out
        // `HasAnyProviderId`.
        let q4 = InternalItemsQuery {
            any_provider_id_equals: vec![("Tmdb".into(), "603".into())],
            ..Default::default()
        };
        assert!(!q4.has_filters());
    }

    #[test]
    fn descendant_of_id_is_a_filter_before_root_resolution() {
        let query = InternalItemsQuery {
            descendant_of_id: Some(Uuid::new_v4()),
            ..Default::default()
        };
        assert!(query.has_filters());
        assert!(query.descendant_roots.is_none());
    }

    #[test]
    fn set_parent_sets_and_clears() {
        let mut q = InternalItemsQuery::default();
        let id = Uuid::from_u128(9);
        q.set_parent(Some((id, BaseItemKind::Folder)));
        assert_eq!(q.parent_id, id);
        assert_eq!(q.parent_type, Some(BaseItemKind::Folder));

        q.set_parent(None);
        assert_eq!(q.parent_id, Uuid::nil());
        assert!(q.parent_type.is_none());
    }

    #[test]
    fn the_known_parent_row_is_the_one_read_for_the_current_parent() {
        let id = Uuid::from_u128(9);
        let row = BaseItemEntity {
            id: id.hyphenated().to_string().to_uppercase(),
            ..BaseItemEntity::default()
        };
        let mut q = InternalItemsQuery {
            parent_id: id,
            parent_row: Some(Arc::new(row.clone())),
            ..InternalItemsQuery::default()
        };
        assert_eq!(
            q.known_parent_row().map(|row| &**row),
            Some(&row),
            "ids compare as Guids"
        );
        q.parent_id = Uuid::from_u128(10);
        assert!(q.known_parent_row().is_none(), "a moved parent");
        q.set_parent(None);
        assert!(q.known_parent_row().is_none(), "no parent");
        q.parent_id = id;
        q.parent_row = None;
        assert!(q.known_parent_row().is_none(), "nothing read");
    }

    #[test]
    fn apply_filters_translates_flags() {
        let mut q = InternalItemsQuery::default();
        q.apply_filters(&[ItemFilter::IsFavorite, ItemFilter::IsPlayed])
            .expect("no conflict");
        assert_eq!(q.is_favorite, Some(true));
        assert_eq!(q.is_played, Some(true));
    }

    #[test]
    fn apply_filters_rejects_conflicts() {
        let mut q = InternalItemsQuery::default();
        assert_eq!(
            q.apply_filters(&[ItemFilter::IsFolder, ItemFilter::IsNotFolder]),
            Err(ConflictingFilters)
        );
        assert_eq!(
            q.apply_filters(&[ItemFilter::Likes, ItemFilter::Dislikes]),
            Err(ConflictingFilters)
        );
    }
}
