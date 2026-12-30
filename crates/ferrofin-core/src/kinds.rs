//! `BaseItem` domain behavior, ported as free functions over [`BaseItemKind`].
//!
//! In Jellyfin the `BaseItem` → `Folder` → `Video` (etc.) class hierarchy carries
//! virtual boolean properties — `IsFolder`, `SupportsPlayedStatus`, … — that
//! each concrete subclass overrides. Ferrofin has no
//! `BaseItem` object graph: item rows are [`ferrofin_db::entities::base_items::BaseItemEntity`]
//! and their *kind* is a [`BaseItemKind`]. The OOP behavior therefore lives here
//! as pure functions keyed on the kind.
//!
//! Each function encodes the C# override table exactly:
//! - "folder" kinds are the `Folder` subclasses
//!   (`Folder`/`AggregateFolder`/`BoxSet`/`Series`/`Season`/`MusicAlbum`/… plus the
//!   `BasePluginFolder` line);
//! - `Video` and its subclasses (`Movie`/`Episode`/`MusicVideo`/`Trailer`/`Video`)
//!   override `SupportsInheritedParentImages` to `true`;
//! - the `IItemByName` kinds (`Genre`/`MusicGenre`/`Studio`/`Year`/`Person`/
//!   `MusicArtist`) are the by-name items.
//!
//! These are the queries the library/DTO layers make against an item's kind.
//! Where an override reads a field of the instance, the function takes that
//! field too: [`supports_played_status`] the row's `MediaType` (a playlist),
//! [`supports_position_ticks_resume`] its `ExtraType` (a video extra).

use ferrofin_model::data::{BaseItemKind, MediaType, UnratedItem};
use ferrofin_model::entities::ExtraType;
use uuid::Uuid;

/// The class-specific `GetBlockUnratedType` overrides. Audio depends on its source.
pub(crate) const UNRATED_KINDS: &[(BaseItemKind, UnratedItem)] = &[
    (BaseItemKind::Movie, UnratedItem::Movie),
    (BaseItemKind::BoxSet, UnratedItem::Movie),
    (BaseItemKind::Series, UnratedItem::Series),
    (BaseItemKind::Season, UnratedItem::Series),
    (BaseItemKind::Episode, UnratedItem::Series),
    (BaseItemKind::Trailer, UnratedItem::Trailer),
    (BaseItemKind::Book, UnratedItem::Book),
    (BaseItemKind::AudioBook, UnratedItem::Book),
    (BaseItemKind::MusicVideo, UnratedItem::Music),
    (BaseItemKind::MusicAlbum, UnratedItem::Music),
    (BaseItemKind::MusicArtist, UnratedItem::Music),
    (BaseItemKind::LiveTvChannel, UnratedItem::LiveTvChannel),
    (BaseItemKind::TvChannel, UnratedItem::LiveTvChannel),
    (BaseItemKind::LiveTvProgram, UnratedItem::LiveTvProgram),
];

/// The unrated category stored by `BaseItemMapper`, shared with direct access.
#[must_use]
pub fn unrated_item(kind: BaseItemKind, channel_source: bool) -> UnratedItem {
    if let Some((_, value)) = UNRATED_KINDS.iter().find(|(stored, _)| *stored == kind) {
        return *value;
    }
    if channel_source || kind == BaseItemKind::Channel {
        UnratedItem::ChannelContent
    } else if kind == BaseItemKind::Audio {
        UnratedItem::Music
    } else {
        UnratedItem::Other
    }
}

/// Whether items of this kind are folders (C# `BaseItem.IsFolder`, overridden to
/// `true` by every `Folder` subclass).
///
/// Note this is the *class-level* default; a persisted row's `IsFolder` column is
/// authoritative for a specific item (e.g. a `Video` that happens to be a DVD
/// folder). Use the column when you have a row, this when you only have the kind.
#[must_use]
pub fn is_folder(kind: BaseItemKind) -> bool {
    matches!(
        kind,
        BaseItemKind::AggregateFolder
            | BaseItemKind::BasePluginFolder
            | BaseItemKind::BoxSet
            | BaseItemKind::Channel
            | BaseItemKind::ChannelFolderItem
            | BaseItemKind::CollectionFolder
            | BaseItemKind::Folder
            | BaseItemKind::ManualPlaylistsFolder
            | BaseItemKind::MusicAlbum
            | BaseItemKind::MusicArtist
            | BaseItemKind::PhotoAlbum
            | BaseItemKind::Playlist
            | BaseItemKind::PlaylistsFolder
            | BaseItemKind::Season
            | BaseItemKind::Series
            | BaseItemKind::UserRootFolder
            | BaseItemKind::UserView
    )
}

/// Whether this kind is a video (`Video` or one of its subclasses).
///
/// The `Video` subclasses drive several of the `Supports*` overrides below.
#[must_use]
pub fn is_video(kind: BaseItemKind) -> bool {
    matches!(
        kind,
        BaseItemKind::Video
            | BaseItemKind::Movie
            | BaseItemKind::Episode
            | BaseItemKind::MusicVideo
            | BaseItemKind::Trailer
    )
}

/// `BaseItem.SupportsPeople` and its overrides: the kinds that carry cast and
/// crew — every video, audio and audiobook, book, series, season, box set and
/// music album. `BaseItem`'s own answer, and so every other kind's, is no.
#[must_use]
pub fn supports_people(kind: BaseItemKind) -> bool {
    is_video(kind)
        || matches!(
            kind,
            BaseItemKind::Audio
                | BaseItemKind::AudioBook
                | BaseItemKind::Book
                | BaseItemKind::Series
                | BaseItemKind::Season
                | BaseItemKind::BoxSet
                | BaseItemKind::MusicAlbum
        )
}

/// The `PresentationUniqueKey` a row of `kind` is stored with — C#
/// `BaseItem.CreatePresentationUniqueKey` and its overrides, which
/// `MetadataService` stamps on every refresh.
///
/// Every value below was read back out of a real Jellyfin 10.11.8 database:
///
/// | kind | stored key |
/// |---|---|
/// | `Movie`, `Episode`, `Series`, `MusicAlbum`, … | own id, `N` form (32 lowercase hex) |
/// | a merged alternate version | the *primary's* id, same form (`Video.cs:327`) |
/// | `Season` | `{series key}-{index:000}` (`Season.cs:131`) |
/// | `Genre`, `MusicGenre`, `Person`, `Studio` | `{Type}-{Name}`, diacritics removed (`Genre.cs:45` → `GetUserDataKeys()[0]`) |
/// | `MusicArtist` | `Artist-{Name}`, diacritics removed (`MusicArtist.cs:152`) |
/// | `Year`, and every other by-name kind | own id — C# gives them no override |
///
/// The key is what a query groups on, so it is how one title with four cuts
/// lists once. Ferrofin used to leave it null on most rows and write the bare
/// album *name* on albums — which grouped two same-named albums by different
/// artists into one.
#[must_use]
pub fn presentation_unique_key(
    kind: BaseItemKind,
    id: Uuid,
    name: Option<&str>,
    primary_version_id: Option<&str>,
    series_key: Option<&str>,
    index_number: Option<i64>,
) -> String {
    let own = id.as_simple().to_string();
    if is_video(kind)
        && let Some(primary) = primary_version_id.filter(|p| !p.is_empty())
    {
        // Already stored in the `N` form by `set_primary_version_id`; a value
        // that arrives hyphenated is normalized so the alternate lands in the
        // primary's group rather than a group of one.
        return Uuid::parse_str(primary)
            .map_or_else(|_| primary.to_owned(), |p| p.as_simple().to_string());
    }
    if kind == BaseItemKind::Season {
        return match (series_key.filter(|k| !k.is_empty()), index_number) {
            (Some(series), Some(index)) => season_presentation_key(series, index),
            _ => own,
        };
    }
    // The by-name arm lives in `ferrofin_db::presentation_key` — the SAME
    // function the boot-time repair calls, so a row this insert writes and a
    // row the repair fixes cannot spell the key two different ways. (They did:
    // migration 0027 backfilled the row's own id where this writes
    // `Person-Bob Parity`.) Diacritics are removed and the case is kept,
    // exactly as `GetUserDataKeys()[0]` builds it — a real 10.11.8 stores
    // `Person-H. Jon Benjamin` and `Artist-Red Hot Chili Peppers`.
    crate::item_type_lookup::stored_type_name(kind)
        .zip(name.filter(|n| !n.is_empty()))
        .and_then(|(type_name, name)| {
            ferrofin_db::presentation_key::by_name_presentation_key(type_name, name)
        })
        .unwrap_or(own)
}

/// A `Season`'s `PresentationUniqueKey`: its series' key, `-`, and its index
/// in C#'s `"000"` format (`Season.CreatePresentationUniqueKey`), so `-1` is
/// `-001`.
#[must_use]
pub fn season_presentation_key(series_key: &str, index: i64) -> String {
    format!(
        "{series_key}-{}",
        ferrofin_util::string_extensions::zero_padded(index, 3)
    )
}

/// The user-data keys of a `Series` — C# `Series.GetUserDataKeys()` (v12.0
/// `MediaBrowser.Controller/Entities/TV/Series.cs:183-203`).
///
/// The base list is the item's own id (`Id.ToString()`, hyphenated); the Imdb,
/// Tvdb and Custom provider ids are each inserted at the **front** in that
/// order, so `[0]` is `Custom ?? Tvdb ?? Imdb ?? id`. Provider-id keys are
/// matched case-insensitively (`ProviderIds` is an `OrdinalIgnoreCase`
/// dictionary) and an empty value counts as absent (`TryGetProviderId`).
#[must_use]
pub fn series_user_data_keys(id: Uuid, provider_ids: &[(String, String)]) -> Vec<String> {
    let provider = |name: &str| {
        provider_ids
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty())
            .map(|(_, v)| v.clone())
    };
    let mut keys = vec![id.hyphenated().to_string()];
    for name in ["Imdb", "Tvdb", "Custom"] {
        if let Some(value) = provider(name) {
            keys.insert(0, value);
        }
    }
    keys
}

/// The `PresentationUniqueKey` a `Series` is stored with — C# 12.0
/// `Series.CreatePresentationUniqueKey()` (`Series.cs:79-127`).
///
/// With the library's `EnableAutomaticSeriesGrouping` off the key is the own
/// id in `N` form, like every other media row. With it on (the default), the
/// grouping key is the first user-data key when the series carries a provider
/// id ([`series_user_data_keys`]), else `"series-" + name.to_lowercase()`
/// (12.0's name fallback — 10.11 had none, so a series without ids kept its
/// own id). The grouping key is then scoped to its libraries: `-{lang}` when
/// a preferred metadata language resolves, then `-{folder}` per collection
/// folder in **ordinal** order of their `N` ids (12.0's `.Order(Ordinal)` —
/// the reason the same series in two libraries now shares one key whichever
/// library scanned it first). A nameless, id-less series falls back to its
/// own id, as upstream's `string.IsNullOrEmpty(groupingKey)` guard does.
///
/// `preferred_metadata_language` is C# `GetPreferredMetadataLanguage()` —
/// the row's own value, else the library's, else the server's — resolved by
/// the caller, which is the one holding the library options.
#[must_use]
pub fn series_presentation_unique_key(
    id: Uuid,
    enable_automatic_series_grouping: bool,
    name: Option<&str>,
    provider_ids: &[(String, String)],
    preferred_metadata_language: Option<&str>,
    collection_folder_ids: &[Uuid],
) -> String {
    let own = id.as_simple().to_string();
    if !enable_automatic_series_grouping {
        return own;
    }
    let user_data_keys = series_user_data_keys(id, provider_ids);
    let grouping_key = if user_data_keys.len() > 1 {
        Some(user_data_keys[0].clone())
    } else {
        // `GetNameBasedGroupingKey`: prefixed with the type so a series can
        // never collide with a same-named item of another kind.
        name.filter(|n| !n.is_empty()).map(|n| {
            format!(
                "series-{}",
                ferrofin_util::string_extensions::lower_invariant(n)
            )
        })
    };
    let Some(mut key) = grouping_key.filter(|k| !k.is_empty()) else {
        return own;
    };
    // `AddLibrariesToPresentationUniqueKey`.
    if let Some(lang) = preferred_metadata_language.filter(|l| !l.is_empty()) {
        key.push('-');
        key.push_str(lang);
    }
    let mut folders: Vec<String> = collection_folder_ids
        .iter()
        .map(|f| f.as_simple().to_string())
        .collect();
    if folders.is_empty() {
        return key;
    }
    folders.sort_unstable();
    key.push('-');
    key.push_str(&folders.join("-"));
    key
}

/// The "item by name" kinds — a genre, studio, year, person, or artist that
/// groups other items rather than being real media (the C# classes that
/// implement `IItemByName`).
pub const ITEM_BY_NAME_KINDS: [BaseItemKind; 6] = [
    BaseItemKind::Genre,
    BaseItemKind::MusicGenre,
    BaseItemKind::Studio,
    BaseItemKind::Year,
    BaseItemKind::Person,
    BaseItemKind::MusicArtist,
];

/// Whether this kind is one of [`ITEM_BY_NAME_KINDS`] (C# `IItemByName`).
#[must_use]
pub fn is_item_by_name(kind: BaseItemKind) -> bool {
    ITEM_BY_NAME_KINDS.contains(&kind)
}

/// Whether `CreateSortName` builds the alphanumeric sort key for this kind
/// (C# `BaseItem.EnableAlphaNumericSorting`, `MediaBrowser.Controller/Entities/
/// BaseItem.cs`).
///
/// `Person` is the ONLY override in either tree — `Person.cs:32` on v10.11.8,
/// `Person.cs:33` on master, both `public override bool
/// EnableAlphaNumericSorting => false` (`git grep EnableAlphaNumericSorting`
/// returns BaseItem.cs and Person.cs and nothing else). It sends
/// `CreateSortName` down its first branch, `return Name.TrimStart();` — the
/// name verbatim, not the lower-cased, article-stripped, digit-padded key.
#[must_use]
pub fn enable_alpha_numeric_sorting(kind: BaseItemKind) -> bool {
    kind != BaseItemKind::Person
}

/// The `SortName` C# would compute for a named item of this kind — the port of
/// `BaseItem.CreateSortName()`, which on 12.0 is `GetSortName(Name,
/// EnableAlphaNumericSorting, config)` (`BaseItem.cs:945`) including its
/// [`enable_alpha_numeric_sorting`] branch.
///
/// One home for the rule, because several write paths (the people
/// repository's inserts, [`saved_sort_name`], and through
/// `metadata_merge::derived_sort_name` [`fallback_sort_name`]) each have to
/// answer the same question, and a `Person` row that any one of them
/// lower-cases stops matching where Jellyfin sorts and filters it.
#[must_use]
pub fn sort_name_for(kind: BaseItemKind, name: &str) -> String {
    ferrofin_util::sort_name::get_sort_name(name, enable_alpha_numeric_sorting(kind))
}

/// The `SortName` C# derives from a non-empty `ForcedSortName` for an item of
/// this kind — `GetSortName(ForcedSortName, EnableAlphaNumericSorting, config)`
/// (12.0 `BaseItem.cs:549`).
///
/// The same rule as [`sort_name_for`], deliberately: since 12.0 a forced sort
/// name is cleaned exactly like an auto-generated one so the two sort together
/// (jellyfin#17388), and `Person` (`EnableAlphaNumericSorting => false`) keeps
/// its override verbatim apart from `TrimStart()`. It is a separate name so a
/// call site reads as the forced branch, and because it bypasses the per-kind
/// `CreateSortName` overrides (episode/season/audio prefixes) that only the
/// derived branch carries.
#[must_use]
pub fn forced_sort_name_for(kind: BaseItemKind, forced: &str) -> String {
    ferrofin_util::sort_name::get_sort_name(forced, enable_alpha_numeric_sorting(kind))
}

/// The `SortName` a save of a named item of this kind stores — the C#
/// `SortName` getter (`BaseItem.cs:540-561`): [`forced_sort_name_for`] when
/// `forced` is non-empty (`string.IsNullOrEmpty`), else [`sort_name_for`].
///
/// For the kinds whose `CreateSortName` is not overridden; an episode, season,
/// track or channel derives its key from more than its name.
#[must_use]
pub fn saved_sort_name(kind: BaseItemKind, name: &str, forced: Option<&str>) -> String {
    match forced.filter(|forced| !forced.is_empty()) {
        Some(forced) => forced_sort_name_for(kind, forced),
        None => sort_name_for(kind, name),
    }
}

/// The `SortName` of a row that has none stored, as upstream's
/// `BaseItem.SortName` getter derives it: the forced sort title's key
/// ([`forced_sort_name_for`]; a `Person`'s verbatim), else the row kind's own
/// `CreateSortName` of its name, the derivation every writer settles with
/// ([`ferrofin_providers::metadata_merge::derived_sort_name`]), which puts
/// an episode, season or track in number order. `None` with neither.
#[must_use]
pub fn fallback_sort_name(
    row: &ferrofin_db::entities::base_items::BaseItemEntity,
) -> Option<String> {
    match row.forced_sort_name.as_deref().filter(|f| !f.is_empty()) {
        Some(forced) => Some(
            match crate::item_type_lookup::kind_from_type_name(&row.type_) {
                Some(kind) => forced_sort_name_for(kind, forced),
                None => ferrofin_util::sort_name::forced_sort_key(forced),
            },
        ),
        None => row
            .name
            .as_deref()
            .map(|name| ferrofin_providers::metadata_merge::derived_sort_name(row, name)),
    }
}

/// Whether items of this kind can own media sources — the rows in
/// `MediaStreamInfos`, `Chapters` and `TrickplayInfos`, and the alternate
/// versions that point at them through `PrimaryVersionId`.
///
/// Stated as an exclusion (`not a folder, not an item-by-name`) rather than a
/// list of media kinds, so a leaf kind can never lose its relations by being
/// forgotten here: only the kinds that provably own none — every `Folder`
/// subclass and every `IItemByName` — are excluded. Upstream never asks the
/// question because a C# `Folder`/`Person` simply has no streams in memory;
/// here the answer decides whether a page pays four DB round trips to learn
/// the same thing.
#[must_use]
pub fn has_media_sources(kind: BaseItemKind) -> bool {
    !is_folder(kind) && !is_item_by_name(kind)
}

/// C# `item is IHasMediaSources`: `Video` and `Audio` with their subclasses,
/// and `LiveTvChannel` (both spellings of its kind).
///
/// Narrower than [`has_media_sources`], which asks whether a row can own
/// stream rows and so admits a `Book` or a `Photo`. Those two are plain
/// `BaseItem`s upstream, so code that branches on the interface leaves them
/// out (`SessionManager.UpdateNowPlayingItem` resolves no media source for
/// them).
#[must_use]
pub fn implements_has_media_sources(kind: BaseItemKind) -> bool {
    is_video(kind)
        || is_audio(kind)
        || matches!(kind, BaseItemKind::LiveTvChannel | BaseItemKind::TvChannel)
}

/// Whether items of this kind inherit parent images — the C#
/// `BaseItem.SupportsInheritedParentImages` override table (v12.0-rc7):
///
/// - `true`: `Folder` (`Folder.cs:97`) and its subclasses unless overridden,
///   `Video` (`Video.cs:60`) and `Audio` (`Audio.cs:52`) and theirs — so
///   `Season` (`Season.cs:40`), `MusicAlbum` (`MusicAlbum.cs:45`), `Episode`
///   (`Episode.cs:53`), plain folders, movies, trailers, music videos, tracks
///   and audio books;
/// - `false`: `Series` (`Series.cs:48`), `MusicArtist` (`MusicArtist.cs:36`),
///   `CollectionFolder` (`:77`), `UserView` (`:62`), `UserRootFolder` (`:36`),
///   `BoxSet` (`:33`), `Playlist` (`Playlist.cs:70`), `PlaylistsFolder`
///   (`:27`), `PhotoAlbum` (`:17`), `Channel` (`Channel.cs:21`),
///   `BasePluginFolder` (`:18`), and every plain `BaseItem` — the by-name
///   kinds, `Book`, `Photo`, the Live TV kinds (`BaseItem.cs:796`).
///
/// This is the gate on `DtoService.AddInheritedImages` (:1632) and the stop
/// rule of its walk (:1714): an Episode inherits from its Season, which
/// inherits from its Series, which stops.
#[must_use]
pub fn supports_inherited_parent_images(kind: BaseItemKind) -> bool {
    if is_video(kind) || is_audio(kind) {
        return true;
    }
    is_folder(kind)
        && !matches!(
            kind,
            BaseItemKind::Series
                | BaseItemKind::MusicArtist
                | BaseItemKind::CollectionFolder
                | BaseItemKind::UserView
                | BaseItemKind::UserRootFolder
                | BaseItemKind::BoxSet
                | BaseItemKind::Playlist
                | BaseItemKind::PlaylistsFolder
                | BaseItemKind::ManualPlaylistsFolder
                | BaseItemKind::PhotoAlbum
                | BaseItemKind::Channel
                | BaseItemKind::BasePluginFolder
        )
}

/// `BaseItem.GetDefaultPrimaryImageAspectRatio()` — what `DtoService.
/// GetPrimaryImageAspectRatio` answers when the primary image is not a local
/// file or its dimensions cannot be read (v12 DtoService.cs:1745-1775). The
/// base returns `0` (`BaseItem.cs:834`); the overrides are poster kinds at
/// `2/3` (`Movie.cs:48`, `Series.cs:71`, `Season.cs:89`, `Trailer.cs:28`,
/// `BoxSet.cs:77`, `Person.cs:59`, `Year.cs:46`), square kinds at `1`
/// (`Audio.cs:80`, `MusicAlbum.cs:94`, `MusicArtist.cs:80`, `MusicGenre.cs:53`,
/// `Genre.cs:50`, `Playlist.cs:116`), `Episode` and `Studio` at `16/9`
/// (`Episode.cs:145`, `Studio.cs:49`), and `AudioBook` back to `0`
/// (`AudioBook.cs:45`). `Photo` derives its own from the stored frame size
/// (`Photo.cs:69-96`) and a Live TV programme from its service; both fall
/// back to `0` here. The `SourceType == Channel` hacks are not reachable.
#[must_use]
pub fn default_primary_image_aspect_ratio(kind: BaseItemKind) -> f64 {
    match kind {
        BaseItemKind::Movie
        | BaseItemKind::Series
        | BaseItemKind::Season
        | BaseItemKind::Trailer
        | BaseItemKind::BoxSet
        | BaseItemKind::Person
        | BaseItemKind::Year => 2.0 / 3.0,
        BaseItemKind::Audio
        | BaseItemKind::MusicAlbum
        | BaseItemKind::MusicArtist
        | BaseItemKind::MusicGenre
        | BaseItemKind::Genre
        | BaseItemKind::Playlist => 1.0,
        BaseItemKind::Episode | BaseItemKind::Studio => 16.0 / 9.0,
        _ => 0.0,
    }
}

/// Whether an item of this kind may be deleted at all — the kind half of
/// C# `BaseItem.CanDelete()` (the per-user content-deletion permission is the
/// caller's concern).
///
/// Structural and by-name rows return `false` and the overrides say why:
/// `Folder.CanDelete` refuses the root (`UserRootFolder.IsRoot`),
/// `AggregateFolder`/`CollectionFolder`/`UserView`/`BasePluginFolder` are hard
/// `false`, and so are `Genre`/`MusicGenre`/`Studio`/`Year` (the `Person` row
/// is metadata-only as well).
///
/// The playlists folder is listed under **both** spellings on purpose.
/// `BasePluginFolder.CanDelete() => false` (v10.11.8
/// `MediaBrowser.Controller/Entities/BasePluginFolder.cs:24`) and
/// `PlaylistsFolder : BasePluginFolder`, but the two names reach this table by
/// different routes: `PlaylistsFolder` is what the row is *stored* as (the FQN
/// `Emby.Server.Implementations.Playlists.PlaylistsFolder` a fresh or adopted
/// 10.11.8 database carries), while `ManualPlaylistsFolder` is only
/// `GetClientTypeName()` — and what an older Ferrofin wrote into the column.
/// `DtoService` resolves `CanDelete` from the **stored** kind, so a table that
/// knew only the client-facing spelling would report `CanDelete: true` on
/// exactly the databases that spell it the upstream way.
/// `MusicArtist.CanDelete` is `!IsAccessedByName`, i.e. only a physically
/// parented artist folder is deletable — hence `has_parent`.
///
/// Deleting one of these rows is never harmless: `BaseItems.ParentId` is a
/// cascading foreign key, so deleting the `UserRootFolder` would take every
/// library and all of its items with it.
#[must_use]
pub fn can_delete(kind: BaseItemKind, has_parent: bool) -> bool {
    match kind {
        BaseItemKind::UserRootFolder
        | BaseItemKind::AggregateFolder
        | BaseItemKind::CollectionFolder
        | BaseItemKind::UserView
        | BaseItemKind::BasePluginFolder
        | BaseItemKind::ManualPlaylistsFolder
        | BaseItemKind::PlaylistsFolder
        | BaseItemKind::Genre
        | BaseItemKind::MusicGenre
        | BaseItemKind::Studio
        | BaseItemKind::Year
        | BaseItemKind::Person => false,
        BaseItemKind::MusicArtist => has_parent,
        _ => true,
    }
}

/// Whether items of this kind track played/unplayed status
/// (C# `BaseItem.SupportsPlayedStatus`).
///
/// Port of `BaseItem.IsTopParent` (`BaseItem.cs:733-757`): true for a
/// `BasePluginFolder` or a `Channel`, for an `IHasCollectionType` whose
/// collection type is `livetv`, and for anything whose parent row is an
/// `AggregateFolder`.
///
/// This is the guard `FolderImageProvider.Supports` applies
/// (`FolderImageProvider.cs:21-33`): a top-parent folder never gets a dynamic
/// Primary. Confirmed against a live 10.11.8 database — the `PlaylistsFolder`
/// row and the physical `/media/*` `Folder` rows have no image row, while the
/// `UserRootFolder` and the `AggregateFolder` do.
///
/// `parent_kind` is the stored kind of the row's `ParentId`, or [`None`] when
/// the row has no parent (a root, which is therefore not a top parent).
#[must_use]
pub fn is_top_parent(
    kind: BaseItemKind,
    parent_kind: Option<BaseItemKind>,
    collection_type: Option<&str>,
) -> bool {
    // `BasePluginFolder` and its 10.11.8 subclass, plus `Channel`.
    if matches!(
        kind,
        BaseItemKind::BasePluginFolder
            | BaseItemKind::PlaylistsFolder
            | BaseItemKind::ManualPlaylistsFolder
            | BaseItemKind::Channel
    ) {
        return true;
    }
    if collection_type.is_some_and(|t| t.eq_ignore_ascii_case("livetv")) {
        return true;
    }
    parent_kind == Some(BaseItemKind::AggregateFolder)
}

/// Whether a folder of this kind derives user data (and `RecursiveItemCount`)
/// from its descendants — port of `Folder.SupportsUserDataFromChildren`
/// (`Folder.cs:139-175`).
///
/// Upstream's comment on the exclusions is "these are just far too slow":
/// `ICollectionFolder`, `UserView`, `UserRootFolder` and `Channel` opt out, as
/// do the by-name rows. Everything else that is a folder — including the
/// `AggregateFolder` — opts in, which is exactly why a live 10.11.8 emits
/// `RecursiveItemCount` on the physical root and not on the user root beside
/// it.
///
/// `ICollectionFolder` is wider than "a library": `BasePluginFolder`
/// implements it too (`BasePluginFolder.cs:12`), so the playlists folder opts
/// out under either of its stored spellings — measured, a live 10.11.8 serves
/// its `Playlists` row with neither `RecursiveItemCount` nor
/// `UserData.UnplayedItemCount`.
///
/// This is the whole of `FillUserDataDtoValues`'s entry guard
/// (`Folder.cs:1798-1803`), so it gates the unplayed count as well as the
/// recursive one.
#[must_use]
pub fn supports_user_data_from_children(kind: BaseItemKind) -> bool {
    if !is_folder(kind) {
        return false;
    }
    !matches!(
        kind,
        BaseItemKind::CollectionFolder
            | BaseItemKind::UserView
            | BaseItemKind::UserRootFolder
            | BaseItemKind::Channel
            // `ICollectionFolder` via `BasePluginFolder`.
            | BaseItemKind::BasePluginFolder
            | BaseItemKind::PlaylistsFolder
            | BaseItemKind::ManualPlaylistsFolder
            // `IItemByName` without dual access — the by-name grouping rows.
            | BaseItemKind::Genre
            | BaseItemKind::MusicGenre
            | BaseItemKind::Studio
            | BaseItemKind::Person
            | BaseItemKind::Year
    )
}

/// The kinds whose rows can store `media` as their `MediaType`, or `None` when no
/// fixed kinds do: `Unknown`, which every other kind stores, and an unnamed value.
///
/// Upstream's `MediaType` is a property of the class: `Video` for `Video` and
/// its subclasses `Movie`, `Episode`, `MusicVideo` and `Trailer` (`Video.cs:253`),
/// `Audio` for `Audio` and `AudioBook` (`Audio.cs:68`), `Photo` (`Photo.cs:17`)
/// and `Book` (`Book.cs:17`). A Live TV channel answers `Audio` for a radio
/// channel and `Video` otherwise (`LiveTvChannel.cs:48`), and a playlist the
/// media type it was made with (`Playlist.cs:87`). `BaseItem` answers `Unknown`.
///
/// `TvChannel` is not listed: it shares `LiveTvChannel`'s stored type name, so
/// compare stored names, not kinds, with what a row holds.
#[must_use]
pub fn kinds_storing_media_type(media: MediaType) -> Option<&'static [BaseItemKind]> {
    use BaseItemKind as Kind;
    match media {
        MediaType::Video => Some(&[
            Kind::Video,
            Kind::Movie,
            Kind::Episode,
            Kind::MusicVideo,
            Kind::Trailer,
            Kind::LiveTvChannel,
            Kind::Playlist,
        ]),
        MediaType::Audio => Some(&[
            Kind::Audio,
            Kind::AudioBook,
            Kind::LiveTvChannel,
            Kind::Playlist,
        ]),
        MediaType::Photo => Some(&[Kind::Photo, Kind::Playlist]),
        MediaType::Book => Some(&[Kind::Book, Kind::Playlist]),
        MediaType::Unknown | MediaType::Unrecognized(_) => None,
    }
}

/// `BaseItem` defaults to `false` (`BaseItem.cs:187`); `Video`
/// (`Video.cs:54`), `Audio` (`Audio.cs:43`), `AudioBook`, `Book` and `Folder`
/// (`Folder.cs:100`) override it to `true`, so ordinary media and the folders
/// that aggregate it support it. Seven container kinds override it back to
/// `false`: `CollectionFolder.cs:74`, `AggregateFolder.cs:50`,
/// `UserRootFolder.cs:39`, `UserView.cs:66`, `PhotoAlbum.cs:14`,
/// `MusicAlbum.cs:51` and `MusicArtist.cs:48`. `Photo`, the Live TV kinds and
/// the by-name grouping kinds are plain `BaseItem`s and keep the `false`
/// default, and a `Playlist` supports it only when its media type is video
/// (`Playlist.cs:73`), hence `media_type` (the row's stored `MediaType`).
///
/// This is the guard `Folder.FillUserDataDtoValues` (`Folder.cs:1973`) puts on
/// `UserData.UnplayedItemCount`, so a kind listed here as `false` must not
/// carry that count.
#[must_use]
pub fn supports_played_status(kind: BaseItemKind, media_type: MediaType) -> bool {
    // `Playlist.cs:73`: only a video playlist tracks played state.
    if kind == BaseItemKind::Playlist {
        return media_type == MediaType::Video;
    }
    !matches!(
        kind,
        // The seven container overrides back to `false`.
        BaseItemKind::CollectionFolder
            | BaseItemKind::AggregateFolder
            | BaseItemKind::UserRootFolder
            | BaseItemKind::UserView
            | BaseItemKind::PhotoAlbum
            | BaseItemKind::MusicAlbum
            // Plain `BaseItem`s keep its `false` (`BaseItem.cs:187`): `Photo`,
            // and the Live TV classes `TvChannel`/`TvProgram` map to
            // (`ItemTypeLookup.cs:57-58`).
            | BaseItemKind::Photo
            | BaseItemKind::LiveTvChannel
            | BaseItemKind::LiveTvProgram
            | BaseItemKind::TvChannel
            | BaseItemKind::TvProgram
    ) && !is_item_by_name(kind)
}

/// Whether an item can resume from a saved position tick (C#
/// `BaseItem.SupportsPositionTicksResume`, `false` by default,
/// `BaseItem.cs:190`).
///
/// `Video` and its subclasses override it to `true` except for `Sample`,
/// `ThemeVideo` and `Trailer` extras (`Video.cs:63-88`); `AudioBook`
/// (`AudioBook.cs:16`) and `Book` (`Book.cs:21`) to `true`. `Audio` does not
/// override it, so a song never keeps a resume point.
#[must_use]
pub fn supports_position_ticks_resume(kind: BaseItemKind, extra_type: Option<ExtraType>) -> bool {
    if is_video(kind) {
        return !matches!(
            extra_type,
            Some(ExtraType::Sample | ExtraType::ThemeVideo | ExtraType::Trailer)
        );
    }
    matches!(kind, BaseItemKind::AudioBook | BaseItemKind::Book)
}

/// Whether this kind is an audio item (`Audio` or `AudioBook`).
///
/// The music/instant-mix code branches on audio-ness; a small helper keeps the
/// match in one place rather than duplicated at each call site.
#[must_use]
pub fn is_audio(kind: BaseItemKind) -> bool {
    matches!(kind, BaseItemKind::Audio | BaseItemKind::AudioBook)
}

/// Whether an item of this kind may go into a playlist — C#
/// `BaseItem.SupportsAddingToPlaylist`, `false` on the base and `true` on
/// `Video` and `Audio` (with every subclass), `MusicAlbum`, `MusicArtist`,
/// `MusicGenre`, `Season` and `Series`. A photo, a book or a person is never
/// added.
#[must_use]
pub fn supports_adding_to_playlist(kind: BaseItemKind) -> bool {
    is_video(kind)
        || is_audio(kind)
        || matches!(
            kind,
            BaseItemKind::MusicAlbum
                | BaseItemKind::MusicArtist
                | BaseItemKind::MusicGenre
                | BaseItemKind::Season
                | BaseItemKind::Series
        )
}

/// Whether this kind carries artist/album-artist DTO fields — the kinds whose
/// C# classes implement `IHasArtist`/`IHasAlbumArtist` (`Audio`, `AudioBook`,
/// `MusicAlbum`, `MusicVideo`). Jellyfin's `DtoService` only attaches
/// `Artists`/`ArtistItems`/`AlbumArtists` behind those interface tests.
#[must_use]
pub fn has_artist_fields(kind: BaseItemKind) -> bool {
    matches!(
        kind,
        BaseItemKind::Audio
            | BaseItemKind::AudioBook
            | BaseItemKind::MusicAlbum
            | BaseItemKind::MusicVideo
    )
}

/// Whether a "similar items" request about an item of this kind runs at all —
/// the C# `LibraryController.GetSimilarItems` guard, which answers an empty
/// result for an `Episode` or for any `IItemByName` other than a
/// `MusicArtist` (genres, studios, years, people, music genres) before a
/// provider is consulted.
///
/// Every other kind passes; whether a local provider then serves it is the
/// similar-items manager's per-kind decision.
#[must_use]
pub fn supports_similarity(kind: BaseItemKind) -> bool {
    kind != BaseItemKind::Episode && !(is_item_by_name(kind) && kind != BaseItemKind::MusicArtist)
}

/// The container a "latest media" row groups under — C#
/// `BaseItem.LatestItemsIndexContainer`, which only three subclasses override:
/// `Episode.LatestItemsIndexContainer => Series`,
/// `Audio.LatestItemsIndexContainer => AlbumEntity` (the nearest `MusicAlbum`
/// ancestor) and `Photo.LatestItemsIndexContainer => AlbumEntity` (the nearest
/// `PhotoAlbum` ancestor). Every other kind — including `MusicVideo`, `Movie`
/// and `Book` — inherits the `null` default and is listed on its own.
///
/// This names the *kind* of the container; resolving the actual row is the
/// caller's job (an episode's `SeriesId`, a track's/photo's parent chain).
#[must_use]
pub fn latest_items_index_container_kind(kind: BaseItemKind) -> Option<BaseItemKind> {
    match kind {
        BaseItemKind::Episode => Some(BaseItemKind::Series),
        BaseItemKind::Audio => Some(BaseItemKind::MusicAlbum),
        BaseItemKind::Photo => Some(BaseItemKind::PhotoAlbum),
        _ => None,
    }
}

/// Whether a `Photo` with the stored `orientation` (the `Data` value, an
/// `ImageOrientation` name) has its images turned upright when served:
/// `ImageProcessor.ProcessImage` sets `autoOrient` unless the orientation is
/// known to be `TopLeft` ("Orientation unknown, so do it").
#[must_use]
pub fn photo_auto_orients(orientation: Option<&str>) -> bool {
    !orientation.is_some_and(|o| o.eq_ignore_ascii_case("TopLeft"))
}

#[cfg(test)]
mod people_tests {
    use super::supports_people;
    use ferrofin_model::data::BaseItemKind;

    /// `SupportsPeople`: true where a class overrides it so, false on
    /// `BaseItem` and the by-name, folder-view and person kinds.
    #[rstest::rstest]
    #[case(BaseItemKind::Movie, true)]
    #[case(BaseItemKind::Episode, true)]
    #[case(BaseItemKind::MusicVideo, true)]
    #[case(BaseItemKind::Trailer, true)]
    #[case(BaseItemKind::Video, true)]
    #[case(BaseItemKind::Series, true)]
    #[case(BaseItemKind::Season, true)]
    #[case(BaseItemKind::Audio, true)]
    #[case(BaseItemKind::AudioBook, true)]
    #[case(BaseItemKind::Book, true)]
    #[case(BaseItemKind::BoxSet, true)]
    #[case(BaseItemKind::MusicAlbum, true)]
    #[case(BaseItemKind::Person, false)]
    #[case(BaseItemKind::Genre, false)]
    #[case(BaseItemKind::MusicGenre, false)]
    #[case(BaseItemKind::Studio, false)]
    #[case(BaseItemKind::MusicArtist, false)]
    #[case(BaseItemKind::Year, false)]
    #[case(BaseItemKind::CollectionFolder, false)]
    #[case(BaseItemKind::UserView, false)]
    #[case(BaseItemKind::Folder, false)]
    #[case(BaseItemKind::Playlist, false)]
    #[case(BaseItemKind::Photo, false)]
    #[case(BaseItemKind::LiveTvChannel, false)]
    #[case(BaseItemKind::LiveTvProgram, false)]
    fn supports_people_follows_the_class_overrides(
        #[case] kind: BaseItemKind,
        #[case] expected: bool,
    ) {
        assert_eq!(supports_people(kind), expected, "{kind:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        has_media_sources, implements_has_media_sources, is_folder, is_item_by_name, is_video,
        kinds_storing_media_type, latest_items_index_container_kind, photo_auto_orients,
        presentation_unique_key, saved_sort_name, series_presentation_unique_key,
        series_user_data_keys, supports_adding_to_playlist, supports_inherited_parent_images,
        supports_played_status, supports_position_ticks_resume, supports_similarity,
    };
    use ferrofin_model::data::{BaseItemKind, MediaType};
    use ferrofin_model::entities::ExtraType;
    use rstest::rstest;

    /// `ImageProcessor.ProcessImage`: only a known `TopLeft` skips orienting.
    #[rstest]
    #[case::top_left(Some("TopLeft"), false)]
    #[case::rotated(Some("RightTop"), true)]
    #[case::mirrored(Some("TopRight"), true)]
    #[case::unknown(None, true)]
    fn photo_auto_orients_unless_known_top_left(
        #[case] orientation: Option<&str>,
        #[case] expected: bool,
    ) {
        assert_eq!(photo_auto_orients(orientation), expected);
    }

    /// The series key a `Season` case carries.
    const SERIES_KEY: Option<&str> = Some("595f611d217e8273327033dd5d500d81");

    /// The C# `SortName` getter: a sort title wins only when
    /// `!string.IsNullOrEmpty`, and goes through the same cleaning as the
    /// name; a `Person` keeps either verbatim apart from `TrimStart()`.
    #[rstest]
    #[case(BaseItemKind::Playlist, "The Road Trip", None, "road trip")]
    #[case(BaseItemKind::Playlist, "The Road Trip", Some(""), "road trip")]
    #[case(BaseItemKind::Playlist, "The Road Trip", Some("The Zed"), "zed")]
    #[case(BaseItemKind::BoxSet, "Heat 2", None, "heat 0000000002")]
    #[case(BaseItemKind::Person, "  Alice Parity", None, "Alice Parity")]
    #[case(
        BaseItemKind::Person,
        "Alice Parity",
        Some("  Parity, Alice"),
        "Parity, Alice"
    )]
    fn saved_sort_name_reads_the_sort_title_first(
        #[case] kind: BaseItemKind,
        #[case] name: &str,
        #[case] forced: Option<&str>,
        #[case] expected: &str,
    ) {
        assert_eq!(saved_sort_name(kind, name, forced), expected);
    }

    /// The presentation keys a real Jellyfin 10.11.8 database stores, read out
    /// of one row per kind and pinned here.
    ///
    /// The spellings are not guessable: `MusicArtist` is prefixed `Artist`, not
    /// `MusicArtist`; `Year` has no override at all despite being an item by
    /// name; and the by-name prefix keeps the display case while dropping
    /// diacritics. A wrong key is invisible until a query groups on it and
    /// silently merges two titles.
    #[rstest]
    // media rows: their own id, `N` form
    #[case(
        BaseItemKind::Movie,
        None,
        None,
        None,
        "0000000000000000000000000000002a"
    )]
    #[case(
        BaseItemKind::Episode,
        None,
        None,
        None,
        "0000000000000000000000000000002a"
    )]
    #[case(
        BaseItemKind::MusicAlbum,
        Some("Californication"),
        None,
        None,
        "0000000000000000000000000000002a"
    )]
    #[case(
        BaseItemKind::Series,
        Some("Breaking Bad"),
        None,
        None,
        "0000000000000000000000000000002a"
    )]
    // by-name rows: `{Type}-{Name}`, diacritics removed, case kept
    #[case(BaseItemKind::Genre, Some("Action"), None, None, "Genre-Action")]
    #[case(
        BaseItemKind::MusicGenre,
        Some("Death Metal"),
        None,
        None,
        "MusicGenre-Death Metal"
    )]
    #[case(
        BaseItemKind::Person,
        Some("H. Jon Benjamin"),
        None,
        None,
        "Person-H. Jon Benjamin"
    )]
    #[case(
        BaseItemKind::Studio,
        Some("1.21 Entertainment"),
        None,
        None,
        "Studio-1.21 Entertainment"
    )]
    #[case(
        BaseItemKind::MusicArtist,
        Some("Red Hot Chili Peppers"),
        None,
        None,
        "Artist-Red Hot Chili Peppers"
    )]
    #[case(BaseItemKind::MusicArtist, Some("Björk"), None, None, "Artist-Bjork")]
    // …but `Year` is NOT one of them
    #[case(
        BaseItemKind::Year,
        Some("1999"),
        None,
        None,
        "0000000000000000000000000000002a"
    )]
    // a season keys off its series and its index, zero-padded to three
    #[case(
        BaseItemKind::Season,
        Some("Season 2"),
        SERIES_KEY,
        Some(2),
        "595f611d217e8273327033dd5d500d81-002"
    )]
    // …and falls back to its own id when either half is missing
    #[case(
        BaseItemKind::Season,
        Some("Season 2"),
        None,
        Some(2),
        "0000000000000000000000000000002a"
    )]
    #[case(
        BaseItemKind::Season,
        Some("Specials"),
        SERIES_KEY,
        None,
        "0000000000000000000000000000002a"
    )]
    // a negative index pads its digits, sign in front: C#'s `ToString("000")`
    #[case(
        BaseItemKind::Season,
        Some("Season -1"),
        SERIES_KEY,
        Some(-1),
        "595f611d217e8273327033dd5d500d81--001"
    )]
    fn presentation_keys_match_the_ones_jellyfin_stores(
        #[case] kind: BaseItemKind,
        #[case] name: Option<&str>,
        #[case] series_key: Option<&str>,
        #[case] index_number: Option<i64>,
        #[case] expected: &str,
    ) {
        assert_eq!(
            presentation_unique_key(
                kind,
                uuid::Uuid::from_u128(0x2a),
                name,
                None,
                series_key,
                index_number
            ),
            expected
        );
    }

    fn ids(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// `Series.GetUserDataKeys()`: Imdb, then Tvdb, then Custom are each
    /// inserted at the front of `[id]`, so the first key is the most
    /// authoritative provider id present.
    #[rstest]
    #[case(&[], &["00000000-0000-0000-0000-00000000002a"])]
    #[case(&[("Imdb", "tt0903747")], &["tt0903747", "00000000-0000-0000-0000-00000000002a"])]
    #[case(
        &[("Imdb", "tt0903747"), ("Tvdb", "81189")],
        &["81189", "tt0903747", "00000000-0000-0000-0000-00000000002a"]
    )]
    #[case(
        &[("tvdb", "81189"), ("Custom", "my-key"), ("Imdb", "tt0903747")],
        &["my-key", "81189", "tt0903747", "00000000-0000-0000-0000-00000000002a"]
    )]
    #[case(&[("Tvdb", ""), ("Tmdb", "1396")], &["00000000-0000-0000-0000-00000000002a"])]
    fn series_user_data_keys_follow_the_csharp_insert_order(
        #[case] provider_ids: &[(&str, &str)],
        #[case] expected: &[&str],
    ) {
        assert_eq!(
            series_user_data_keys(uuid::Uuid::from_u128(0x2a), &ids(provider_ids)),
            expected
        );
    }

    const FOLDER_A: uuid::Uuid = uuid::Uuid::from_u128(0xaaaa);
    const FOLDER_B: uuid::Uuid = uuid::Uuid::from_u128(0xbbbb);

    /// 12.0 `Series.CreatePresentationUniqueKey()`: provider id (one or the
    /// first of several), the `series-{name}` fallback when there is none,
    /// the language suffix, and the folders joined in ORDINAL order whatever
    /// order the caller resolved them in.
    #[rstest]
    // one provider id, one folder
    #[case(true, Some("Breaking Bad"), &[("Tvdb", "81189")], Some("en"), &[FOLDER_A],
           "81189-en-0000000000000000000000000000aaaa")]
    // several provider ids: the first user-data key wins
    #[case(true, Some("Breaking Bad"), &[("Imdb", "tt0903747"), ("Tvdb", "81189")], Some("en"),
           &[FOLDER_A], "81189-en-0000000000000000000000000000aaaa")]
    // none: the name fallback, lower-cased
    #[case(true, Some("Breaking Bad"), &[], Some("en"), &[FOLDER_A],
           "series-breaking bad-en-0000000000000000000000000000aaaa")]
    // .NET uses simple invariant casing, without contextual final sigma or
    // the full-lowercase expansion of dotted capital I.
    #[case(true, Some("ΟΣ"), &[], None, &[], "series-οσ")]
    #[case(true, Some("οσ"), &[], None, &[], "series-οσ")]
    #[case(true, Some("İ"), &[], None, &[], "series-İ")]
    // folder ordering is ordinal regardless of the caller's order
    #[case(true, Some("Breaking Bad"), &[("Tvdb", "81189")], Some("en"), &[FOLDER_B, FOLDER_A],
           "81189-en-0000000000000000000000000000aaaa-0000000000000000000000000000bbbb")]
    #[case(true, Some("Breaking Bad"), &[("Tvdb", "81189")], Some("en"), &[FOLDER_A, FOLDER_B],
           "81189-en-0000000000000000000000000000aaaa-0000000000000000000000000000bbbb")]
    // no language, no folders: the bare grouping key
    #[case(true, Some("Breaking Bad"), &[("Tvdb", "81189")], None, &[], "81189")]
    #[case(true, Some("Breaking Bad"), &[("Tvdb", "81189")], Some(""), &[], "81189")]
    // no name and no ids: the own id, as `base.CreatePresentationUniqueKey()`
    #[case(true, None, &[], Some("en"), &[FOLDER_A], "0000000000000000000000000000002a")]
    #[case(true, Some(""), &[], Some("en"), &[FOLDER_A], "0000000000000000000000000000002a")]
    // grouping off: always the own id
    #[case(false, Some("Breaking Bad"), &[("Tvdb", "81189")], Some("en"), &[FOLDER_A],
           "0000000000000000000000000000002a")]
    fn series_presentation_keys_match_jellyfin_12(
        #[case] grouping: bool,
        #[case] name: Option<&str>,
        #[case] provider_ids: &[(&str, &str)],
        #[case] lang: Option<&str>,
        #[case] folders: &[uuid::Uuid],
        #[case] expected: &str,
    ) {
        assert_eq!(
            series_presentation_unique_key(
                uuid::Uuid::from_u128(0x2a),
                grouping,
                name,
                &ids(provider_ids),
                lang,
                folders
            ),
            expected
        );
    }

    /// A merged alternate keys off the PRIMARY, which is what puts the two rows
    /// in one group (`Video.cs:327`) — in `N` form whichever form the pointer
    /// column happens to hold.
    #[rstest]
    #[case("0000000000000000000000000000007b")]
    #[case("00000000-0000-0000-0000-00000000007B")]
    fn a_merged_alternate_keys_off_its_primary(#[case] primary: &str) {
        assert_eq!(
            presentation_unique_key(
                BaseItemKind::Movie,
                uuid::Uuid::from_u128(0x2a),
                Some("Blade Runner"),
                Some(primary),
                None,
                None,
            ),
            "0000000000000000000000000000007b"
        );
    }

    /// The `LatestItemsIndexContainer` override table: only `Episode`, `Audio`
    /// and `Photo` group; `MusicVideo` in particular does NOT (it inherits the
    /// `Video` default) — the old handler grouped it under its parent.
    #[rstest]
    #[case(BaseItemKind::Episode, Some(BaseItemKind::Series))]
    #[case(BaseItemKind::Audio, Some(BaseItemKind::MusicAlbum))]
    #[case(BaseItemKind::Photo, Some(BaseItemKind::PhotoAlbum))]
    #[case(BaseItemKind::MusicVideo, None)]
    #[case(BaseItemKind::Movie, None)]
    #[case(BaseItemKind::Book, None)]
    #[case(BaseItemKind::Video, None)]
    #[case(BaseItemKind::Series, None)]
    #[case(BaseItemKind::MusicAlbum, None)]
    fn latest_index_container_follows_the_csharp_overrides(
        #[case] kind: BaseItemKind,
        #[case] expected: Option<BaseItemKind>,
    ) {
        assert_eq!(latest_items_index_container_kind(kind), expected);
    }

    // The controller guard: `item is Episode || (item is IItemByName &&
    // item is not MusicArtist)` short-circuits; everything else proceeds.
    #[test]
    fn similarity_guard_matches_the_controller_rule() {
        for kind in [
            BaseItemKind::Episode,
            BaseItemKind::Genre,
            BaseItemKind::MusicGenre,
            BaseItemKind::Studio,
            BaseItemKind::Year,
            BaseItemKind::Person,
        ] {
            assert!(!supports_similarity(kind), "{kind:?} must short-circuit");
        }
        for kind in [
            BaseItemKind::MusicArtist,
            BaseItemKind::Movie,
            BaseItemKind::Series,
            BaseItemKind::MusicAlbum,
            BaseItemKind::Audio,
            BaseItemKind::Trailer,
            BaseItemKind::BoxSet,
        ] {
            assert!(supports_similarity(kind), "{kind:?} must proceed");
        }
    }

    #[test]
    fn folders_match_the_csharp_hierarchy() {
        assert!(is_folder(BaseItemKind::Folder));
        assert!(is_folder(BaseItemKind::Series));
        assert!(is_folder(BaseItemKind::MusicAlbum));
        assert!(is_folder(BaseItemKind::BoxSet));
        assert!(!is_folder(BaseItemKind::Movie));
        assert!(!is_folder(BaseItemKind::Audio));
        assert!(!is_folder(BaseItemKind::Genre));
    }

    #[test]
    fn videos_support_inherited_parent_images() {
        for kind in [
            BaseItemKind::Movie,
            BaseItemKind::Episode,
            BaseItemKind::Video,
            BaseItemKind::MusicVideo,
            BaseItemKind::Trailer,
        ] {
            assert!(is_video(kind));
            assert!(supports_inherited_parent_images(kind));
        }
    }

    /// `IHasMediaSources` is implemented by `Video`, `Audio` and
    /// `LiveTvChannel` only: a book and a photo own stream rows here
    /// ([`has_media_sources`]) but are plain `BaseItem`s upstream.
    #[rstest]
    #[case(BaseItemKind::Movie, true)]
    #[case(BaseItemKind::Episode, true)]
    #[case(BaseItemKind::Video, true)]
    #[case(BaseItemKind::MusicVideo, true)]
    #[case(BaseItemKind::Trailer, true)]
    #[case(BaseItemKind::Audio, true)]
    #[case(BaseItemKind::AudioBook, true)]
    #[case(BaseItemKind::LiveTvChannel, true)]
    #[case(BaseItemKind::TvChannel, true)]
    #[case(BaseItemKind::Book, false)]
    #[case(BaseItemKind::Photo, false)]
    #[case(BaseItemKind::LiveTvProgram, false)]
    #[case(BaseItemKind::Series, false)]
    #[case(BaseItemKind::MusicAlbum, false)]
    #[case(BaseItemKind::Genre, false)]
    fn the_has_media_sources_interface_is_video_audio_and_channels(
        #[case] kind: BaseItemKind,
        #[case] expected: bool,
    ) {
        assert_eq!(implements_has_media_sources(kind), expected);
        if expected {
            assert!(has_media_sources(kind), "{kind:?} owns stream rows too");
        }
    }

    /// The v12 `SupportsInheritedParentImages` override table, one case per
    /// override the walk depends on: Episode → Season → Series(stop),
    /// Audio → MusicAlbum → MusicArtist(stop), Movie → CollectionFolder(stop).
    #[rstest]
    #[case(BaseItemKind::Episode, true)]
    #[case(BaseItemKind::Season, true)]
    #[case(BaseItemKind::Series, false)]
    #[case(BaseItemKind::Audio, true)]
    #[case(BaseItemKind::AudioBook, true)]
    #[case(BaseItemKind::MusicAlbum, true)]
    #[case(BaseItemKind::MusicArtist, false)]
    #[case(BaseItemKind::Movie, true)]
    #[case(BaseItemKind::Folder, true)]
    #[case(BaseItemKind::AggregateFolder, true)]
    #[case(BaseItemKind::CollectionFolder, false)]
    #[case(BaseItemKind::UserView, false)]
    #[case(BaseItemKind::UserRootFolder, false)]
    #[case(BaseItemKind::BoxSet, false)]
    #[case(BaseItemKind::Playlist, false)]
    #[case(BaseItemKind::PlaylistsFolder, false)]
    #[case(BaseItemKind::PhotoAlbum, false)]
    #[case(BaseItemKind::Channel, false)]
    #[case(BaseItemKind::Person, false)]
    #[case(BaseItemKind::Genre, false)]
    #[case(BaseItemKind::Book, false)]
    #[case(BaseItemKind::Photo, false)]
    #[case(BaseItemKind::LiveTvChannel, false)]
    fn inherited_parent_images_follow_the_override_table(
        #[case] kind: BaseItemKind,
        #[case] expected: bool,
    ) {
        assert_eq!(supports_inherited_parent_images(kind), expected);
    }

    /// `GetDefaultPrimaryImageAspectRatio` overrides — what a remote or
    /// unreadable primary image reports.
    #[rstest]
    #[case(BaseItemKind::Series, 2.0 / 3.0)]
    #[case(BaseItemKind::Movie, 2.0 / 3.0)]
    #[case(BaseItemKind::Season, 2.0 / 3.0)]
    #[case(BaseItemKind::Episode, 16.0 / 9.0)]
    #[case(BaseItemKind::MusicAlbum, 1.0)]
    #[case(BaseItemKind::Audio, 1.0)]
    #[case(BaseItemKind::Studio, 16.0 / 9.0)]
    #[case(BaseItemKind::AudioBook, 0.0)]
    #[case(BaseItemKind::Folder, 0.0)]
    #[case(BaseItemKind::Book, 0.0)]
    fn default_primary_image_aspect_ratio_follows_the_overrides(
        #[case] kind: BaseItemKind,
        #[case] expected: f64,
    ) {
        assert!((super::default_primary_image_aspect_ratio(kind) - expected).abs() < 1e-12);
    }

    #[test]
    fn audio_music_and_similarity_helpers() {
        use super::{is_audio, supports_similarity};
        assert!(is_audio(BaseItemKind::Audio));
        assert!(is_audio(BaseItemKind::AudioBook));
        assert!(!is_audio(BaseItemKind::Movie));

        assert!(supports_similarity(BaseItemKind::Movie));
        assert!(supports_similarity(BaseItemKind::MusicAlbum));
        assert!(!supports_similarity(BaseItemKind::Genre));
        // The controller guard stops only episodes and by-name kinds; a plain
        // folder proceeds (and then finds no local provider).
        assert!(supports_similarity(BaseItemKind::Folder));
    }

    #[test]
    fn structural_and_by_name_kinds_cannot_be_deleted() {
        use super::can_delete;
        for kind in [
            BaseItemKind::UserRootFolder,
            BaseItemKind::AggregateFolder,
            BaseItemKind::CollectionFolder,
            BaseItemKind::UserView,
            BaseItemKind::BasePluginFolder,
            // Both spellings of the plugin folder: `PlaylistsFolder` is the
            // STORED type (`BasePluginFolder.CanDelete() => false`), and
            // `ManualPlaylistsFolder` is `GetClientTypeName()` — which is what
            // an older Ferrofin persisted. `has_parent` is `true` here because
            // upstream really does parent this row, so the `MusicArtist` arm
            // must not be what saves it.
            BaseItemKind::PlaylistsFolder,
            BaseItemKind::ManualPlaylistsFolder,
            // …under BOTH spellings: 10.11.8 stores
            // `…Playlists.PlaylistsFolder` and only *renders* it as
            // `ManualPlaylistsFolder`, and a `BasePluginFolder` is hard `false`
            // whichever name the row carries.
            BaseItemKind::PlaylistsFolder,
            BaseItemKind::Genre,
            BaseItemKind::Year,
            BaseItemKind::Person,
        ] {
            assert!(!can_delete(kind, true), "{kind:?}");
        }
        // `MusicArtist.CanDelete => !IsAccessedByName`.
        assert!(!can_delete(BaseItemKind::MusicArtist, false));
        assert!(can_delete(BaseItemKind::MusicArtist, true));
        for kind in [
            BaseItemKind::Movie,
            BaseItemKind::Episode,
            BaseItemKind::Series,
            BaseItemKind::BoxSet,
            BaseItemKind::Playlist,
            BaseItemKind::Folder,
        ] {
            assert!(can_delete(kind, false), "{kind:?}");
        }
    }

    /// `Folder.SupportsUserDataFromChildren` (`Folder.cs:139-175`) — the gate
    /// on `RecursiveItemCount`. The split is the reason a live 10.11.8 emits
    /// the field on the `AggregateFolder` and not on the `UserRootFolder`.
    #[test]
    fn only_the_folders_upstream_allows_derive_user_data_from_children() {
        use super::is_top_parent;
        use super::supports_user_data_from_children as supports;
        for kind in [
            BaseItemKind::CollectionFolder,
            BaseItemKind::UserView,
            BaseItemKind::UserRootFolder,
            BaseItemKind::Channel,
            BaseItemKind::Genre,
            BaseItemKind::Studio,
            BaseItemKind::Year,
            BaseItemKind::Person,
            // Not a folder at all.
            BaseItemKind::Movie,
        ] {
            assert!(!supports(kind), "{kind:?}");
        }
        for kind in [
            BaseItemKind::AggregateFolder,
            BaseItemKind::Folder,
            BaseItemKind::Season,
            BaseItemKind::Series,
            BaseItemKind::MusicAlbum,
            BaseItemKind::Playlist,
        ] {
            assert!(supports(kind), "{kind:?}");
        }
        // `BasePluginFolder : Folder, ICollectionFolder` (BasePluginFolder.cs:12),
        // so the playlists folder is excluded under both spellings — a live
        // 10.11.8 serves its `Playlists` row with neither `RecursiveItemCount`
        // nor `UserData.UnplayedItemCount`.
        assert!(!supports(BaseItemKind::PlaylistsFolder));
        assert!(!supports(BaseItemKind::ManualPlaylistsFolder));
        assert!(!supports(BaseItemKind::BasePluginFolder));
        // `BaseItem.IsTopParent` (BaseItem.cs:733-757), the guard
        // `FolderImageProvider.Supports` applies.
        assert!(is_top_parent(BaseItemKind::PlaylistsFolder, None, None));
        assert!(is_top_parent(
            BaseItemKind::ManualPlaylistsFolder,
            None,
            None
        ));
        assert!(is_top_parent(BaseItemKind::Channel, None, None));
        assert!(is_top_parent(
            BaseItemKind::Folder,
            Some(BaseItemKind::AggregateFolder),
            None
        ));
        assert!(is_top_parent(BaseItemKind::UserView, None, Some("livetv")));
        assert!(!is_top_parent(BaseItemKind::UserRootFolder, None, None));
        assert!(!is_top_parent(BaseItemKind::AggregateFolder, None, None));
        assert!(!is_top_parent(
            BaseItemKind::Folder,
            Some(BaseItemKind::CollectionFolder),
            None
        ));
    }

    #[test]
    fn by_name_kinds_do_not_support_played_status() {
        for kind in [
            BaseItemKind::Genre,
            BaseItemKind::MusicGenre,
            BaseItemKind::Studio,
            BaseItemKind::Year,
            BaseItemKind::Person,
            BaseItemKind::MusicArtist,
        ] {
            assert!(is_item_by_name(kind));
            assert!(!supports_played_status(kind, MediaType::Unknown));
        }
        assert!(supports_played_status(
            BaseItemKind::Movie,
            MediaType::Unknown
        ));
    }

    /// The seven container kinds that override `SupportsPlayedStatus` back to
    /// `false` (`CollectionFolder.cs:74`, `AggregateFolder.cs:50`,
    /// `UserRootFolder.cs:39`, `UserView.cs:66`, `PhotoAlbum.cs:14`,
    /// `MusicAlbum.cs:51`, `MusicArtist.cs:48`) — the ones whose DTOs must not
    /// carry `UserData.UnplayedItemCount`.
    #[test]
    fn container_kinds_override_played_status_off() {
        for kind in [
            BaseItemKind::CollectionFolder,
            BaseItemKind::AggregateFolder,
            BaseItemKind::UserRootFolder,
            BaseItemKind::UserView,
            BaseItemKind::PhotoAlbum,
            BaseItemKind::MusicAlbum,
            BaseItemKind::MusicArtist,
        ] {
            assert!(
                !supports_played_status(kind, MediaType::Unknown),
                "{kind:?}"
            );
        }
        // `Folder.SupportsPlayedStatus => true` still holds for the aggregating
        // kinds that do not override it.
        for kind in [
            BaseItemKind::Series,
            BaseItemKind::Season,
            BaseItemKind::BoxSet,
            BaseItemKind::Folder,
            // Neither `BasePluginFolder` nor `PlaylistsFolder` overrides
            // `SupportsPlayedStatus`, so both spellings keep `Folder`'s `true`
            // — pinned so the stored-kind switch cannot silently move it.
            BaseItemKind::PlaylistsFolder,
            BaseItemKind::ManualPlaylistsFolder,
        ] {
            assert!(supports_played_status(kind, MediaType::Unknown), "{kind:?}");
        }
    }

    /// Upstream's `SupportsPlayedStatus` table: `BaseItem` (`BaseItem.cs:187`)
    /// is `false`, which `Photo` and the Live TV classes inherit (`TvChannel` and
    /// `TvProgram` are `LiveTvChannel` and `LiveTvProgram`,
    /// `ItemTypeLookup.cs:57-58`); `Video` (`Video.cs:54`), `Audio`
    /// (`Audio.cs:43`), `AudioBook` (`AudioBook.cs:19`), `Book` (`Book.cs:19`)
    /// and `Folder` (`Folder.cs:100`) are `true`.
    #[rstest]
    #[case(BaseItemKind::Photo, false)]
    #[case(BaseItemKind::LiveTvChannel, false)]
    #[case(BaseItemKind::LiveTvProgram, false)]
    #[case(BaseItemKind::TvChannel, false)]
    #[case(BaseItemKind::TvProgram, false)]
    #[case(BaseItemKind::Video, true)]
    #[case(BaseItemKind::Movie, true)]
    #[case(BaseItemKind::Episode, true)]
    #[case(BaseItemKind::Audio, true)]
    #[case(BaseItemKind::AudioBook, true)]
    #[case(BaseItemKind::Book, true)]
    #[case(BaseItemKind::Folder, true)]
    fn played_status_follows_the_upstream_overrides(
        #[case] kind: BaseItemKind,
        #[case] expected: bool,
    ) {
        assert_eq!(
            supports_played_status(kind, MediaType::Unknown),
            expected,
            "{kind:?}"
        );
    }

    /// Upstream's `SupportsPositionTicksResume` table: `BaseItem` is `false`
    /// (`BaseItem.cs:190`), and `Audio` does not override it, so a song never
    /// keeps a resume point; `Video` (`Video.cs:63`), `AudioBook`
    /// (`AudioBook.cs:16`) and `Book` (`Book.cs:21`) resume; `LiveTvChannel`
    /// overrides it to `false` (`LiveTvChannel.cs:24`).
    #[rstest]
    #[case(BaseItemKind::Audio, false)]
    #[case(BaseItemKind::Photo, false)]
    #[case(BaseItemKind::LiveTvChannel, false)]
    #[case(BaseItemKind::Folder, false)]
    #[case(BaseItemKind::Video, true)]
    #[case(BaseItemKind::Movie, true)]
    #[case(BaseItemKind::Episode, true)]
    #[case(BaseItemKind::MusicVideo, true)]
    #[case(BaseItemKind::Trailer, true)]
    #[case(BaseItemKind::AudioBook, true)]
    #[case(BaseItemKind::Book, true)]
    fn position_resume_follows_the_upstream_overrides(
        #[case] kind: BaseItemKind,
        #[case] expected: bool,
    ) {
        assert_eq!(
            supports_position_ticks_resume(kind, None),
            expected,
            "{kind:?}"
        );
    }

    /// Each class's `MediaType` override at v12.4 is in its media type's list, and
    /// no other kind is: `Video.cs:253` (and `Movie`, `Episode`, `MusicVideo`,
    /// `Trailer` below it), `Audio.cs:68` (and `AudioBook`), `Photo.cs:17`,
    /// `Book.cs:17`, `LiveTvChannel.cs:48` and `Playlist.cs:87`.
    #[rstest]
    #[case(
        MediaType::Video,
        &[
            BaseItemKind::Video, BaseItemKind::Movie, BaseItemKind::Episode,
            BaseItemKind::MusicVideo, BaseItemKind::Trailer,
            BaseItemKind::LiveTvChannel, BaseItemKind::Playlist,
        ]
    )]
    #[case(
        MediaType::Audio,
        &[
            BaseItemKind::Audio, BaseItemKind::AudioBook,
            BaseItemKind::LiveTvChannel, BaseItemKind::Playlist,
        ]
    )]
    #[case(MediaType::Photo, &[BaseItemKind::Photo, BaseItemKind::Playlist])]
    #[case(MediaType::Book, &[BaseItemKind::Book, BaseItemKind::Playlist])]
    fn kinds_storing_a_media_type_follow_the_class_overrides(
        #[case] media_type: MediaType,
        #[case] expected: &[BaseItemKind],
    ) {
        assert_eq!(kinds_storing_media_type(media_type), Some(expected));
    }

    /// Every other class stores `Unknown`, so no list of kinds stands for it, nor
    /// for a value this build does not name.
    #[rstest]
    #[case(MediaType::Unknown)]
    #[case(MediaType::Unrecognized(9))]
    fn no_fixed_kinds_store_an_unknown_media_type(#[case] media_type: MediaType) {
        assert_eq!(kinds_storing_media_type(media_type), None);
    }

    /// `Playlist.SupportsPlayedStatus => MediaType == Video` (`Playlist.cs:73`).
    #[rstest]
    #[case(MediaType::Video, true)]
    #[case(MediaType::Audio, false)]
    #[case(MediaType::Unknown, false)]
    fn playlist_played_status_follows_its_media_type(
        #[case] media_type: MediaType,
        #[case] expected: bool,
    ) {
        assert_eq!(
            supports_played_status(BaseItemKind::Playlist, media_type),
            expected
        );
    }

    /// `Video.SupportsPositionTicksResume` (`Video.cs:63-88`) is `false` for
    /// `Sample`, `ThemeVideo` and `Trailer` extras and `true` for every other
    /// extra type and for a main video.
    #[rstest]
    #[case(Some(ExtraType::Sample), false)]
    #[case(Some(ExtraType::ThemeVideo), false)]
    #[case(Some(ExtraType::Trailer), false)]
    #[case(Some(ExtraType::Clip), true)]
    #[case(Some(ExtraType::BehindTheScenes), true)]
    #[case(None, true)]
    fn video_extras_resume_unless_sample_theme_or_trailer(
        #[case] extra_type: Option<ExtraType>,
        #[case] expected: bool,
    ) {
        for kind in [
            BaseItemKind::Video,
            BaseItemKind::Trailer,
            BaseItemKind::Movie,
        ] {
            assert_eq!(
                supports_position_ticks_resume(kind, extra_type),
                expected,
                "{kind:?} {extra_type:?}"
            );
        }
    }

    /// `BaseItem.SupportsAddingToPlaylist` is `false`; `Video` and `Audio`
    /// (with their subclasses), `MusicAlbum`, `MusicArtist`, `MusicGenre`,
    /// `Season` and `Series` override it to `true`.
    #[rstest]
    #[case(BaseItemKind::Audio, true)]
    #[case(BaseItemKind::AudioBook, true)]
    #[case(BaseItemKind::Video, true)]
    #[case(BaseItemKind::Movie, true)]
    #[case(BaseItemKind::Episode, true)]
    #[case(BaseItemKind::MusicVideo, true)]
    #[case(BaseItemKind::Trailer, true)]
    #[case(BaseItemKind::MusicAlbum, true)]
    #[case(BaseItemKind::MusicArtist, true)]
    #[case(BaseItemKind::MusicGenre, true)]
    #[case(BaseItemKind::Season, true)]
    #[case(BaseItemKind::Series, true)]
    #[case(BaseItemKind::Photo, false)]
    #[case(BaseItemKind::Book, false)]
    #[case(BaseItemKind::Person, false)]
    #[case(BaseItemKind::Genre, false)]
    #[case(BaseItemKind::BoxSet, false)]
    #[case(BaseItemKind::Playlist, false)]
    #[case(BaseItemKind::Folder, false)]
    fn which_kinds_a_playlist_takes(#[case] kind: BaseItemKind, #[case] expected: bool) {
        assert_eq!(supports_adding_to_playlist(kind), expected);
    }
}
