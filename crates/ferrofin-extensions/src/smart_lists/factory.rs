// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Builds an [`Operand`] for one item and user: upstream's `OperandFactory`
//! (`GetMediaType` and its extractors) with the slice of
//! `RefreshQueueService.RefreshCache` it reads.
//!
//! Upstream reads each item's data through `ILibraryManager` as it builds the
//! operand and caches it per refresh. Here the reading is a separate,
//! asynchronous step: [`RefreshCache::prepare`] loads, in a few batch
//! queries, everything the requested [`ExtractionGroup`]s need for a set of
//! items and users, and [`RefreshCache::operand`] then builds each operand
//! from the cache without touching the database. `prepare` is additive, so
//! the engine's two phases (cheap groups for every candidate, then the
//! expensive ones for the survivors) each load only what they add.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Timelike, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::UserItemDataDto;
use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::entities_media::MediaStream;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    LibraryManager, UserDataManager, UserManager, VirtualFolderManager,
};
use ferrofin_traits::smart_lists::{
    CatalogContainer, CatalogPerson, ContainerKind, SmartListCatalog,
};
use uuid::Uuid;

use super::ancestors::{self, AncestorIds, AncestorTree, TreeNode};
use super::aspect_ratio;
use super::operand::{AncestorValues, CategorizedPeople, IN_PROGRESS, Operand, PLAYED, UNPLAYED};

/// The provider name SmartLists tags the playlists and collections it
/// creates with (upstream `ProviderKeys.SmartLists`).
pub const SMART_LISTS_PROVIDER: &str = "SmartLists";

/// How deep collection membership may follow nested collections (upstream
/// clamps the list's setting to 0–10).
pub const MAX_COLLECTION_DEPTH: i32 = 10;

/// A set of extraction groups: upstream's `[Flags] enum ExtractionGroup`.
///
/// The factory fills only the operand fields of the groups a list's rules
/// read; every other field keeps its default. The expensive groups (every
/// one outside [`ExtractionGroup::CHEAP`]) make the engine filter in two
/// phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExtractionGroup(u32);

#[allow(missing_docs)] // each constant is the upstream member of the same name
impl ExtractionGroup {
    pub const NONE: Self = Self(0);
    /// `AudioLanguages`, `DefaultAudioLanguages` and `SubtitleLanguages`:
    /// the same streams serve all three.
    pub const AUDIO_LANGUAGES: Self = Self(1 << 0);
    pub const AUDIO_QUALITY: Self = Self(1 << 1);
    pub const VIDEO_QUALITY: Self = Self(1 << 2);
    pub const PEOPLE: Self = Self(1 << 3);
    pub const COLLECTIONS: Self = Self(1 << 4);
    pub const PLAYLISTS: Self = Self(1 << 5);
    pub const NEXT_UNWATCHED: Self = Self(1 << 6);
    pub const SERIES_NAME: Self = Self(1 << 7);
    pub const PARENT_TAGS: Self = Self(1 << 8);
    pub const PARENT_STUDIOS: Self = Self(1 << 9);
    pub const PARENT_GENRES: Self = Self(1 << 10);
    pub const SIMILAR_TO: Self = Self(1 << 11);
    pub const LAST_EPISODE_AIR_DATE: Self = Self(1 << 12);
    pub const FILE_INFO: Self = Self(1 << 13);
    pub const LIBRARY_INFO: Self = Self(1 << 14);
    pub const AUDIO_METADATA: Self = Self(1 << 15);
    pub const TEXT_CONTENT: Self = Self(1 << 16);
    pub const ITEM_LISTS: Self = Self(1 << 17);
    pub const USER_DATA: Self = Self(1 << 18);
    pub const DATES: Self = Self(1 << 19);
    pub const EXTERNAL_LISTS: Self = Self(1 << 20);
    pub const PARENT_FAVORITE: Self = Self(1 << 21);

    /// The cheap groups (upstream `FieldRegistry.CheapExtractionGroups`):
    /// conditional but fast, they never make the engine filter in two phases.
    pub const CHEAP: Self = Self(
        Self::FILE_INFO.0
            | Self::LIBRARY_INFO.0
            | Self::AUDIO_METADATA.0
            | Self::TEXT_CONTENT.0
            | Self::ITEM_LISTS.0
            | Self::USER_DATA.0
            | Self::DATES.0,
    );

    /// The groups of `self` and `other`, usable in a constant.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every group of `other` is in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any group of `other` is in `self`.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// `self` without the groups of `other`.
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Whether any group of `self` is expensive.
    #[must_use]
    pub const fn is_expensive(self) -> bool {
        self.without(Self::CHEAP).0 != 0
    }

    /// The raw bits.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl std::ops::BitOr for ExtractionGroup {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for ExtractionGroup {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// The list being built, kept out of its own `Collections` and `Playlists`
/// results: upstream's `ListOrigin`.
///
/// Matched by identity only, never by name: the `SmartLists` provider id the
/// list tags its Jellyfin playlist or collection with, or a stored Jellyfin
/// item id. A list that merely shares the name is matched normally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListOrigin {
    key: String,
    jellyfin_item_ids: HashSet<Uuid>,
}

impl ListOrigin {
    /// The origin of list `key` (the plugin's own list id), whose Jellyfin
    /// playlists or collection are `jellyfin_item_ids` (none before the list
    /// exists in the library; one per user for an all-users playlist).
    #[must_use]
    pub fn new(key: impl Into<String>, jellyfin_item_ids: impl IntoIterator<Item = Uuid>) -> Self {
        Self {
            key: key.into(),
            jellyfin_item_ids: jellyfin_item_ids.into_iter().collect(),
        }
    }

    /// The list id, part of the per-item cache keys so origin-filtered
    /// results are never shared between lists.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Whether `container` is the list being built. The provider-id tether
    /// is checked first: the stored id can be stale while a recovery repairs
    /// it.
    #[must_use]
    pub fn matches(&self, container: &CatalogContainer) -> bool {
        (!self.key.is_empty()
            && container
                .smart_list_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(&self.key)))
            || self.jellyfin_item_ids.contains(&container.id)
    }
}

/// What to extract for one list: upstream's `MediaTypeExtractionOptions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionOptions {
    /// The groups to fill.
    pub required_groups: ExtractionGroup,
    /// Whether a series nobody has started has a next unwatched episode
    /// (its first).
    pub include_unwatched_series: bool,
    /// The users other than the list's whom rules name (`UserId`), each a
    /// GUID in any `Guid.TryParse` form.
    pub additional_user_ids: Vec<String>,
    /// The list being built.
    pub origin: Option<ListOrigin>,
    /// How deep collection membership follows nested collections (0 for
    /// direct members only; clamped to 0–10).
    pub collection_recursion_depth: i32,
}

impl Default for ExtractionOptions {
    fn default() -> Self {
        Self {
            required_groups: ExtractionGroup::NONE,
            include_unwatched_series: true,
            additional_user_ids: Vec::new(),
            origin: None,
            collection_recursion_depth: 1,
        }
    }
}

impl ExtractionOptions {
    fn has(&self, group: ExtractionGroup) -> bool {
        self.required_groups.contains(group)
    }

    /// The additional users that parse as GUIDs (upstream logs and skips the
    /// rest).
    fn additional_users(&self) -> Vec<Uuid> {
        let mut seen = HashSet::new();
        self.additional_user_ids
            .iter()
            .filter_map(|id| {
                let parsed = Uuid::parse_str(id.trim()).ok();
                if parsed.is_none() {
                    tracing::warn!(user_id = %id, "SmartLists: invalid user ID format");
                }
                parsed
            })
            .filter(|id| seen.insert(*id))
            .collect()
    }
}

/// Which items a user may see: the slice of `ILibraryManager` the factory's
/// `GetItemList(new InternalItemsQuery(user) { … })` reads carry.
#[async_trait]
pub trait ItemVisibility: Send + Sync {
    /// The ids of `ids` that `user` can see, in input order.
    async fn visible_ids(&self, ids: &[Uuid], user: &UserEntity)
    -> Result<Vec<Uuid>, ServiceError>;
}

fn _assert_object_safe_item_visibility(_: &dyn ItemVisibility) {}

/// [`ItemVisibility`] through the library manager's own check.
pub struct LibraryVisibility(pub Arc<dyn LibraryManager>);

#[async_trait]
impl ItemVisibility for LibraryVisibility {
    async fn visible_ids(
        &self,
        ids: &[Uuid],
        user: &UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        self.0.get_visible_item_ids(ids, user).await
    }
}

/// The managers the factory reads through.
#[derive(Clone)]
pub struct CatalogServices {
    /// The batch reads.
    pub catalog: Arc<dyn SmartListCatalog>,
    /// A user's visibility.
    pub library: Arc<dyn ItemVisibility>,
    /// Per-user data.
    pub user_data: Arc<dyn UserDataManager>,
    /// The users rules name.
    pub users: Arc<dyn UserManager>,
    /// The libraries.
    pub virtual_folders: Arc<dyn VirtualFolderManager>,
}

/// Why a refresh's data could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum FactoryError {
    /// A rule names a user that no longer exists, which stops the list's
    /// refresh (upstream throws `InvalidOperationException`).
    #[error(
        "User with ID {0} not found. This playlist rule references a user that no longer exists."
    )]
    UserNotFound(String),
    /// The library could not be read.
    #[error(transparent)]
    Service(#[from] ServiceError),
}

/// A user's data on one item: the fields of `UserItemData` the rules read.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct UserData {
    played: bool,
    playback_position_ticks: i64,
    play_count: i32,
    is_favorite: bool,
    rating: Option<f64>,
    last_played: Option<DateTime<Utc>>,
}

impl From<&UserItemDataDto> for UserData {
    fn from(dto: &UserItemDataDto) -> Self {
        Self {
            played: dto.played,
            playback_position_ticks: dto.playback_position_ticks,
            play_count: dto.play_count,
            is_favorite: dto.is_favorite,
            rating: dto.rating,
            last_played: dto.last_played_date,
        }
    }
}

/// An item's row, parsed once.
#[derive(Debug, Clone)]
struct Item {
    row: BaseItemEntity,
    id: Uuid,
    kind: Option<BaseItemKind>,
    node: TreeNode,
}

impl Item {
    fn new(row: BaseItemEntity) -> Option<Self> {
        let id = Uuid::parse_str(&row.id).ok()?;
        let kind = BaseItemKind::from_stored_type_name(&row.type_);
        let node = TreeNode {
            id,
            kind,
            parent_id: parse_guid(row.parent_id.as_deref()),
            owner_id: parse_guid(row.owner_id.as_deref()),
            path: row.path.clone(),
            containing_folder_path: containing_folder_path(&row),
            tags: split_pipe(row.tags.as_deref()),
            studios: split_pipe(row.studios.as_deref()),
            genres: split_pipe(row.genres.as_deref()),
        };
        Some(Self {
            row,
            id,
            kind,
            node,
        })
    }

    fn is(&self, kind: BaseItemKind) -> bool {
        self.kind == Some(kind)
    }
}

/// A series' next unwatched episode, with its season and episode numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NextEpisode {
    id: Uuid,
    season: i32,
    episode: i32,
}

/// A number column as the `int?` upstream reads.
fn number(value: Option<i64>) -> Option<i32> {
    value.and_then(|v| i32::try_from(v).ok())
}

/// A non-empty GUID column.
fn parse_guid(value: Option<&str>) -> Option<Uuid> {
    value
        .and_then(|v| Uuid::parse_str(v).ok())
        .filter(|id| !id.is_nil())
}

/// A pipe-joined multi-value column (`Genres`, `Tags`, `Artists`, …).
fn split_pipe(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split('|')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `BaseItem.ContainingFolderPath`: the path of a folder, the directory of a
/// file.
fn containing_folder_path(row: &BaseItemEntity) -> Option<String> {
    let path = row.path.as_deref()?;
    if row.is_folder {
        return Some(path.to_owned());
    }
    Some(path.rfind('/').map_or_else(String::new, |at| {
        if at == 0 {
            "/".to_owned()
        } else {
            path[..at].to_owned()
        }
    }))
}

/// `Path.GetFileName`.
fn file_name(path: Option<&str>) -> String {
    path.filter(|p| !p.is_empty())
        .map_or_else(String::new, |p| {
            p.rsplit('/').next().unwrap_or_default().to_owned()
        })
}

/// `SafeToUnixTimeSeconds`: whole seconds, 0 for `DateTime.MinValue` (the
/// value an unset date reads as).
fn unix_seconds(date: Option<DateTime<Utc>>) -> f64 {
    match date {
        Some(d)
            if !(d.year() == 1
                && d.ordinal() == 1
                && d.num_seconds_from_midnight() == 0
                && d.nanosecond() == 0) =>
        {
            #[allow(clippy::cast_precision_loss)] // dates fit a double exactly
            let seconds = d.timestamp() as f64;
            seconds
        }
        _ => 0.0,
    }
}

/// The name C# gives an enum value (`ToString()`), from its wire form.
fn enum_name(value: impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

/// The user id as a per-user map key (`Guid.ToString("N")`).
fn user_key(user: Uuid) -> String {
    user.simple().to_string()
}

/// The upstream `MediaTypes` name of an item's type (`GetItemTypeName`).
///
/// The C# switch tests classes in order, so an `AudioBook` (a subclass of
/// `Audio`) reads `Audio` and a `Trailer` reads `Video`; a type with no
/// mapping reads as its class name.
fn item_type_name(item: &Item) -> String {
    let name = match item.kind {
        Some(BaseItemKind::Episode) => "Episode",
        Some(BaseItemKind::Series) => "Series",
        Some(BaseItemKind::Movie) => "Movie",
        Some(BaseItemKind::Audio | BaseItemKind::AudioBook) => "Audio",
        Some(BaseItemKind::MusicVideo) => "MusicVideo",
        Some(BaseItemKind::Trailer | BaseItemKind::Video) => "Video",
        Some(BaseItemKind::Photo) => "Photo",
        Some(BaseItemKind::Book) => "Book",
        Some(BaseItemKind::LiveTvChannel) => "LiveTvChannel",
        Some(BaseItemKind::Season) => "Season",
        Some(BaseItemKind::MusicAlbum) => "MusicAlbum",
        Some(BaseItemKind::BoxSet) => "Collection",
        Some(BaseItemKind::Playlist) => "Playlist",
        _ => {
            return item
                .row
                .type_
                .rsplit('.')
                .next()
                .unwrap_or_default()
                .to_owned();
        }
    };
    name.to_owned()
}

/// The `ExtraType` name of an extra, empty for any other item.
fn extra_type_name(row: &BaseItemEntity) -> String {
    const NAMES: [&str; 12] = [
        "Unknown",
        "Clip",
        "Trailer",
        "BehindTheScenes",
        "DeletedScene",
        "Interview",
        "Scene",
        "Sample",
        "ThemeSong",
        "ThemeVideo",
        "Featurette",
        "Short",
    ];
    let Some(value) = row.extra_type else {
        return String::new();
    };
    usize::try_from(value)
        .ok()
        .and_then(|i| NAMES.get(i))
        .map_or_else(|| value.to_string(), |name| (*name).to_owned())
}

/// Whether the row is an extra (`OperandFactory.IsExtra`): it has an
/// `ExtraType`.
pub(crate) fn is_extra(row: &BaseItemEntity) -> bool {
    !extra_type_name(row).is_empty()
}

/// The series of an episode row, when it names one
/// (`OperandFactory.TryGetEpisodeSeriesGuid`).
pub(crate) fn episode_series_id(row: &BaseItemEntity) -> Option<Uuid> {
    if BaseItemKind::from_stored_type_name(&row.type_) != Some(BaseItemKind::Episode) {
        return None;
    }
    parse_guid(row.series_id.as_deref())
}

/// Whether the item is a `Video` (whose 3D format the rules read).
pub(crate) fn is_video(kind: Option<BaseItemKind>) -> bool {
    matches!(
        kind,
        Some(
            BaseItemKind::Movie
                | BaseItemKind::Episode
                | BaseItemKind::MusicVideo
                | BaseItemKind::Trailer
                | BaseItemKind::Video
        )
    )
}

/// A key of the `Data` column's JSON, when it holds a non-null value.
fn data_value(row: &BaseItemEntity, key: &str) -> Option<serde_json::Value> {
    let data = row.data.as_deref().filter(|d| d.contains(key))?;
    match serde_json::from_str::<serde_json::Value>(data).ok()? {
        serde_json::Value::Object(mut map) => map.remove(key).filter(|v| !v.is_null()),
        _ => None,
    }
}

/// `CategorizePeople`: each credit filed under its kind, a name once per
/// list, the actors' and guest stars' roles de-duplicated without regard to
/// case.
#[must_use]
pub fn categorize_people(credits: &[CatalogPerson]) -> CategorizedPeople {
    fn push(list: &mut Vec<String>, name: &str) {
        if !list.iter().any(|n| n == name) {
            list.push(name.to_owned());
        }
    }
    let mut people = CategorizedPeople::default();
    let mut all = HashSet::new();
    let mut roles_seen = HashSet::new();
    for credit in credits {
        let name = credit.name.as_str();
        if name.is_empty() {
            continue;
        }
        if all.insert(name) {
            people.all_people.push(name.to_owned());
        }
        let mut role = || {
            if let Some(role) = credit
                .role
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                && roles_seen.insert(role.to_lowercase())
            {
                people.actor_roles.push(role.to_owned());
            }
        };
        match credit.person_type.as_deref().unwrap_or_default() {
            "Actor" => {
                role();
                push(&mut people.actors, name);
            }
            "GuestStar" => {
                role();
                push(&mut people.guest_stars, name);
            }
            "Director" => push(&mut people.directors, name),
            "Composer" => push(&mut people.composers, name),
            "Writer" => push(&mut people.writers, name),
            "Producer" => push(&mut people.producers, name),
            "Conductor" => push(&mut people.conductors, name),
            "Lyricist" => push(&mut people.lyricists, name),
            "Arranger" => push(&mut people.arrangers, name),
            "SoundEngineer" => push(&mut people.sound_engineers, name),
            "Mixer" => push(&mut people.mixers, name),
            "Remixer" => push(&mut people.remixers, name),
            "Creator" => push(&mut people.creators, name),
            "Artist" => push(&mut people.person_artists, name),
            "AlbumArtist" => push(&mut people.person_album_artists, name),
            "Author" => push(&mut people.authors, name),
            "Illustrator" => push(&mut people.illustrators, name),
            "Penciler" => push(&mut people.pencilers, name),
            "Inker" => push(&mut people.inkers, name),
            "Colorist" => push(&mut people.colorists, name),
            "Letterer" => push(&mut people.letterers, name),
            "CoverArtist" => push(&mut people.cover_artists, name),
            "Editor" => push(&mut people.editors, name),
            "Translator" => push(&mut people.translators, name),
            _ => {}
        }
    }
    people
}

/// The resolution label of the highest video stream (`ExtractResolution`
/// over `MediaStreamHelper.GetMaxVideoHeight`); empty without one.
#[must_use]
pub fn resolution_label(streams: &[MediaStream]) -> &'static str {
    let max_height = max_video_height(streams);
    match max_height {
        h if h <= 0 => "",
        h if h <= 480 => "480p",
        h if h <= 720 => "720p",
        h if h <= 1080 => "1080p",
        h if h <= 1440 => "1440p",
        h if h <= 2160 => "4K",
        _ => "8K",
    }
}

/// The highest video stream height (`MediaStreamHelper.GetMaxVideoHeight`),
/// 0 without one.
#[must_use]
pub fn max_video_height(streams: &[MediaStream]) -> i32 {
    streams
        .iter()
        .filter(|s| s.stream_type == MediaStreamType::Video)
        .filter_map(|s| s.height)
        .fold(0, i32::max)
}

/// The stored display ratio of the first video stream with a valid one,
/// verbatim (`MediaStreamHelper.GetAspectRatio`); empty without one.
#[must_use]
pub fn aspect_ratio_of(streams: &[MediaStream]) -> String {
    streams
        .iter()
        .filter(|s| s.stream_type == MediaStreamType::Video)
        .filter_map(|s| s.aspect_ratio.as_deref())
        .find(|ratio| aspect_ratio::is_valid(ratio))
        .unwrap_or_default()
        .to_owned()
}

/// `ExtractAudioLanguages` and `ExtractSubtitleLanguages`.
fn extract_languages(operand: &mut Operand, streams: &[MediaStream]) {
    for stream in streams {
        let Some(language) = stream.language.as_deref().filter(|l| !l.is_empty()) else {
            continue;
        };
        let push = |list: &mut Vec<String>| {
            if !list.iter().any(|l| l == language) {
                list.push(language.to_owned());
            }
        };
        match stream.stream_type {
            MediaStreamType::Audio => {
                push(&mut operand.audio_languages);
                if stream.is_default {
                    push(&mut operand.default_audio_languages);
                }
            }
            MediaStreamType::Subtitle => push(&mut operand.subtitle_languages),
            _ => {}
        }
    }
}

/// `ExtractAudioQuality`: the first audio stream that says anything.
fn extract_audio_quality(operand: &mut Operand, streams: &[MediaStream]) {
    for stream in streams
        .iter()
        .filter(|s| s.stream_type == MediaStreamType::Audio)
    {
        if let Some(bitrate) = stream.bit_rate.filter(|b| *b > 0) {
            operand.audio_bitrate = bitrate / 1000;
        }
        if let Some(rate) = stream.sample_rate.filter(|r| *r > 0) {
            operand.audio_sample_rate = rate;
        }
        if let Some(depth) = stream.bit_depth.filter(|d| *d > 0) {
            operand.audio_bit_depth = depth;
        }
        if let Some(codec) = stream.codec.as_deref().filter(|c| !c.is_empty()) {
            operand.audio_codec = codec.to_uppercase();
        }
        if let Some(profile) = stream.profile.as_deref().filter(|p| !p.is_empty()) {
            profile.clone_into(&mut operand.audio_profile);
        }
        if let Some(channels) = stream.channels.filter(|c| *c > 0) {
            operand.audio_channels = channels;
        }
        if operand.audio_bitrate > 0
            || operand.audio_sample_rate > 0
            || operand.audio_bit_depth > 0
            || !operand.audio_codec.is_empty()
            || !operand.audio_profile.is_empty()
            || operand.audio_channels > 0
        {
            break;
        }
    }
}

/// `ExtractResolution`, `ExtractAspectRatio`, `ExtractFramerate` and
/// `ExtractVideoQuality`. A video stream always has a range (`Unknown` at
/// worst), so codec, profile and range come from the first one.
fn extract_video_quality(operand: &mut Operand, streams: &[MediaStream]) {
    resolution_label(streams).clone_into(&mut operand.resolution);
    operand.aspect_ratio = aspect_ratio_of(streams);
    operand.framerate = streams
        .iter()
        .filter(|s| s.stream_type == MediaStreamType::Video)
        .find_map(|s| s.real_frame_rate.filter(|r| *r > 0.0));
    if let Some(stream) = streams
        .iter()
        .find(|s| s.stream_type == MediaStreamType::Video)
    {
        if let Some(codec) = stream.codec.as_deref().filter(|c| !c.is_empty()) {
            operand.video_codec = codec.to_uppercase();
        }
        if let Some(profile) = stream.profile.as_deref().filter(|p| !p.is_empty()) {
            profile.clone_into(&mut operand.video_profile);
        }
        operand.video_range = enum_name(stream.video_range());
        operand.video_range_type = enum_name(stream.video_range_type());
    }
}

/// `CalculatePlaybackStatus`.
fn playback_status(data: Option<&UserData>) -> &'static str {
    match data {
        Some(d) if d.played => PLAYED,
        Some(d) if d.playback_position_ticks > 0 => IN_PROGRESS,
        _ => UNPLAYED,
    }
}

/// The most recent play of `children` (`Calculate*LastPlayedDate`).
fn max_last_played<'a>(children: impl Iterator<Item = Option<&'a UserData>>) -> f64 {
    children
        .flatten()
        .filter_map(|d| d.last_played)
        .max()
        .map_or(-1.0, |d| unix_seconds(Some(d)))
}

/// The children of a container the factory aggregates over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ChildSet {
    /// A series' episodes visible to the user, missing ones left out
    /// (`GetValidSeriesEpisodes` before its season filter).
    SeriesEpisodes,
    /// A series' episodes visible to the user, missing ones included (the
    /// next-unwatched episode list).
    SeriesEpisodesWithMissing,
    /// A season's episodes visible to the user, missing ones left out.
    SeasonEpisodes,
    /// An album's tracks visible to the user.
    AlbumTracks,
}

impl ChildSet {
    fn kind(self) -> BaseItemKind {
        match self {
            Self::AlbumTracks => BaseItemKind::Audio,
            _ => BaseItemKind::Episode,
        }
    }

    fn exclude_virtual(self) -> bool {
        !matches!(self, Self::SeriesEpisodesWithMissing | Self::AlbumTracks)
    }
}

/// One library: its row and its locations (`VirtualFolderInfo`).
#[derive(Debug, Clone)]
struct Library {
    name: String,
    id: Option<Uuid>,
    locations: Vec<String>,
}

/// `NormalizePathForPrefixMatch`.
fn normalize_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `IsPathInLocation`: the path is the location or below it, compared
/// without regard to case.
fn is_path_in_location(path: Option<&str>, location: &str) -> bool {
    let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
        return false;
    };
    let path = normalize_path(path).to_lowercase();
    let location = normalize_path(location).to_lowercase();
    path == location || path.starts_with(&format!("{location}/"))
}

/// The data of one refresh: upstream's `RefreshCache`, filled by
/// [`Self::prepare`] and read by [`Self::operand`].
#[derive(Default)]
pub struct RefreshCache {
    /// Every row read: candidates, ancestors, libraries, children, series.
    items: HashMap<Uuid, Item>,
    /// Item ids whose parents and owners are loaded too.
    closed: HashSet<Uuid>,
    providers: HashMap<Uuid, HashMap<String, String>>,
    providers_loaded: HashSet<Uuid>,
    people: HashMap<Uuid, CategorizedPeople>,
    people_loaded: HashSet<Uuid>,
    streams: HashMap<Uuid, Vec<MediaStream>>,
    streams_loaded: HashSet<Uuid>,
    users: HashMap<Uuid, Arc<UserEntity>>,
    user_data: HashMap<(Uuid, Uuid), UserData>,
    user_data_loaded: HashSet<(Uuid, Uuid)>,
    /// `(container, user, set)` → the visible children, in no order.
    children: HashMap<(Uuid, Uuid, ChildSet), Vec<Uuid>>,
    /// Series → the premiere of its latest present episode (Unix seconds).
    last_episode_air_date: HashMap<Uuid, f64>,
    libraries: Option<Vec<Library>>,
    box_sets: Option<Vec<CatalogContainer>>,
    playlists: Option<Vec<CatalogContainer>>,
    /// User → the box sets they can see.
    visible_box_sets: HashMap<Uuid, HashSet<Uuid>>,
    /// An extra → the series that owns it, for an extra's `SeriesName`
    /// (filled by whoever fetches the extras, upstream `FetchExtras`).
    extra_owner_series: HashMap<Uuid, Uuid>,
    ancestor_values: HashMap<Uuid, Arc<AncestorValues>>,
    ancestor_ids: HashMap<Uuid, AncestorIds>,
    /// `(series, user, include unwatched series)` → the next unwatched
    /// episode, with its season and episode numbers.
    next_unwatched: HashMap<(Uuid, Uuid, bool), Option<NextEpisode>>,
    /// `(user, depth)` → collection id → its members at that depth.
    collection_members: HashMap<(Uuid, i32), HashMap<Uuid, HashSet<Uuid>>>,
    /// `(container, user)` → the box set's or playlist's members the user
    /// sees, in the container's order (`CollectionDirectChildren`,
    /// `CollectionChildItems`, `PlaylistChildItems`).
    container_children: HashMap<(Uuid, Uuid), Vec<Uuid>>,
    /// A series, season or album → the children the orders aggregate over,
    /// for no user in particular (`SeriesEpisodesForAggregation`, …).
    aggregation_children: HashMap<Uuid, Vec<Uuid>>,
    /// A video → its alternate versions; read once per video.
    alternate_versions: HashMap<Uuid, Vec<Uuid>>,
    alternate_versions_loaded: HashSet<Uuid>,
}

impl RefreshCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `extra` belongs to `series` (upstream's
    /// `ExtraOwnerSeriesId`), so the extra's `SeriesName` is the series'.
    pub fn set_extra_owner_series(&mut self, extra: Uuid, series: Uuid) {
        self.extra_owner_series.insert(extra, series);
    }

    // ---- Drain-wide upkeep (`RefreshQueueService.RefreshCache`) ----
    //
    // The refresh queue keeps one cache per user for a whole drain, so what
    // a refresh writes or a library event changes mid-drain is patched in
    // here, as upstream's `OnPlaylistWritten`, `OnContainerRemoved`,
    // `InvalidateUserData` and `InvalidateContainerChildren` do.

    /// `OnPlaylistWritten`: the playlist `written` now holds `members`. An
    /// already-read playlist snapshot gets the new members (or the playlist,
    /// when it was created this drain); its cached children go.
    pub fn on_playlist_written(&mut self, written: CatalogContainer) {
        let id = written.id;
        if let Some(playlists) = self.playlists.as_mut() {
            match playlists.iter_mut().find(|p| p.id == id) {
                Some(existing) => *existing = written,
                None => playlists.push(written),
            }
        }
        self.container_children
            .retain(|(container, _), _| *container != id);
    }

    /// `OnCollectionWritten`: the box set `written` now holds its members.
    /// An already-read box set snapshot gets the new members (or the box
    /// set, when it was created this drain, which the snapshot's users then
    /// see); its cached children and the membership caches built from the
    /// snapshot go.
    pub fn on_collection_written(&mut self, written: CatalogContainer) {
        let id = written.id;
        if let Some(box_sets) = self.box_sets.as_mut() {
            if let Some(existing) = box_sets.iter_mut().find(|c| c.id == id) {
                *existing = written;
            } else {
                box_sets.push(written);
                for visible in self.visible_box_sets.values_mut() {
                    visible.insert(id);
                }
            }
        }
        self.container_children
            .retain(|(container, _), _| *container != id);
        self.collection_members.clear();
    }

    /// `OnContainerRemoved`: a box set or playlist deleted this drain (a
    /// list below its minimum) leaves the snapshots and the caches built
    /// from them.
    pub fn on_container_removed(&mut self, id: Uuid) {
        if let Some(box_sets) = self.box_sets.as_mut() {
            box_sets.retain(|c| c.id != id);
        }
        if let Some(playlists) = self.playlists.as_mut() {
            playlists.retain(|c| c.id != id);
        }
        for visible in self.visible_box_sets.values_mut() {
            visible.remove(&id);
        }
        self.container_children
            .retain(|(container, _), _| *container != id);
        self.collection_members.clear();
    }

    /// `InvalidateUserData`: forgets one item's data for one user, so the
    /// next read goes to the user-data manager.
    pub fn invalidate_user_data(&mut self, item: Uuid, user: Uuid) {
        self.user_data.remove(&(item, user));
        self.user_data_loaded.remove(&(item, user));
    }

    /// `InvalidateContainerChildren`: drops the cached child lists of the
    /// containers `item` belongs to (an episode's season and series, a
    /// track's parent and album) or, for a series, season or album, its
    /// own; `row` is the item's row when the caller has it (an added item),
    /// else the cached one is used (a removed item). Returns the entries
    /// dropped.
    pub fn invalidate_container_children(
        &mut self,
        item: Uuid,
        row: Option<&BaseItemEntity>,
    ) -> usize {
        let row = row.or_else(|| self.items.get(&item).map(|i| &i.row));
        let Some(row) = row else {
            return 0;
        };
        let mut containers: Vec<Uuid> = Vec::with_capacity(2);
        match BaseItemKind::from_stored_type_name(&row.type_) {
            Some(BaseItemKind::Episode) => {
                containers.extend(parse_guid(row.season_id.as_deref()));
                containers.extend(parse_guid(row.series_id.as_deref()));
            }
            Some(BaseItemKind::Audio) => {
                let parent = parse_guid(row.parent_id.as_deref());
                containers.extend(parent);
                // `AlbumEntity`: the nearest album above, for a track in a
                // sub-folder of its album.
                let mut next = parent;
                let mut seen = HashSet::new();
                while let Some(id) = next.filter(|id| seen.insert(*id)) {
                    let Some(ancestor) = self.items.get(&id) else {
                        break;
                    };
                    if ancestor.is(BaseItemKind::MusicAlbum) {
                        containers.push(id);
                        break;
                    }
                    next = ancestor.node.parent_id;
                }
            }
            Some(BaseItemKind::Season | BaseItemKind::Series | BaseItemKind::MusicAlbum) => {
                containers.push(item);
            }
            _ => {}
        }
        containers.retain(|id| !id.is_nil());
        containers.sort_unstable();
        containers.dedup();
        containers
            .into_iter()
            .map(|id| self.invalidate_container(id))
            .sum()
    }

    /// Drops the child lists cached for the container `id`, the per-user
    /// ones and the next-unwatched episodes derived from them included.
    pub fn invalidate_container(&mut self, id: Uuid) -> usize {
        let before =
            self.children.len() + self.aggregation_children.len() + self.next_unwatched.len();
        self.children
            .retain(|(container, _, _), _| *container != id);
        self.aggregation_children.remove(&id);
        self.next_unwatched
            .retain(|(series, _, _), _| *series != id);
        before - (self.children.len() + self.aggregation_children.len() + self.next_unwatched.len())
    }

    /// The per-list part of upstream's drain: the ancestor memos
    /// (`AncestorValuesById`, `AncestorItemsById`) last one list refresh, so
    /// a retagged season or library shows in the next list.
    pub fn clear_ancestor_memo(&mut self) {
        self.ancestor_values.clear();
        self.ancestor_ids.clear();
    }

    /// Loads what building `items`' operands for `user` with `options`
    /// needs and the cache does not hold yet.
    ///
    /// # Errors
    /// [`FactoryError::UserNotFound`] when `user` or a rule's user does not
    /// exist; [`FactoryError::Service`] when the library cannot be read.
    pub async fn prepare(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
        user: Uuid,
        options: &ExtractionOptions,
    ) -> Result<(), FactoryError> {
        self.load_items(services, items).await?;
        let items: Vec<Uuid> = items
            .iter()
            .copied()
            .filter(|id| self.items.contains_key(id))
            .collect();
        let mut users = vec![user];
        users.extend(options.additional_users());
        let groups = options.required_groups;
        let reads_user_data =
            groups.intersects(ExtractionGroup::USER_DATA | ExtractionGroup::NEXT_UNWATCHED);
        if reads_user_data || groups.intersects(ExtractionGroup::PARENT_FAVORITE) {
            self.load_users(services, &users).await?;
        } else {
            self.load_users(services, &[user]).await?;
        }

        // Tier 0: the provider ids are always read.
        self.load_providers(services, &items).await?;

        if groups.contains(ExtractionGroup::SERIES_NAME) {
            let series: Vec<Uuid> = items.iter().filter_map(|id| self.series_of(*id)).collect();
            self.load_items(services, &series).await?;
        }
        if groups.intersects(
            ExtractionGroup::AUDIO_LANGUAGES
                | ExtractionGroup::AUDIO_QUALITY
                | ExtractionGroup::VIDEO_QUALITY,
        ) {
            self.load_streams(services, &items).await?;
        }
        if groups.contains(ExtractionGroup::PEOPLE) {
            self.load_people(services, &items).await?;
        }
        if reads_user_data {
            self.load_user_data_aggregates(services, &items, &users, options)
                .await?;
        }
        if groups.intersects(
            ExtractionGroup::PARENT_TAGS
                | ExtractionGroup::PARENT_STUDIOS
                | ExtractionGroup::PARENT_GENRES
                | ExtractionGroup::PARENT_FAVORITE
                | ExtractionGroup::LIBRARY_INFO,
        ) {
            self.load_ancestors(services, &items).await?;
            self.load_libraries(services).await?;
        }
        if groups.contains(ExtractionGroup::PARENT_FAVORITE) {
            let mut nodes: HashSet<Uuid> = HashSet::new();
            for id in &items {
                let item = &self.items[id].node;
                nodes.extend(
                    ancestors::resolve_ancestors(
                        item,
                        &Tree(&self.items, self.libraries.as_deref().unwrap_or_default()),
                        &mut self.ancestor_ids,
                    )
                    .iter()
                    .copied(),
                );
            }
            let nodes: Vec<Uuid> = nodes.into_iter().collect();
            for user in &users {
                self.load_user_data(services, &nodes, *user).await?;
            }
        }
        if groups.contains(ExtractionGroup::COLLECTIONS) {
            self.load_box_sets(services, user).await?;
        }
        if groups.contains(ExtractionGroup::PLAYLISTS) && self.playlists.is_none() {
            self.playlists = Some(services.catalog.containers(ContainerKind::Playlist).await?);
        }
        if groups.contains(ExtractionGroup::LAST_EPISODE_AIR_DATE) {
            self.load_last_episode_air_dates(services, &items).await?;
        }
        Ok(())
    }

    /// The series an item's `SeriesName` comes from: an episode's series,
    /// or the owner of an extra.
    fn series_of(&self, id: Uuid) -> Option<Uuid> {
        let item = self.items.get(&id)?;
        if item.is(BaseItemKind::Episode) {
            return parse_guid(item.row.series_id.as_deref());
        }
        self.extra_owner_series.get(&id).copied()
    }

    async fn load_items(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
    ) -> Result<(), FactoryError> {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| !self.items.contains_key(id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for row in services.catalog.items(&missing).await? {
            if let Some(item) = Item::new(row) {
                self.items.insert(item.id, item);
            }
        }
        Ok(())
    }

    async fn load_users(
        &mut self,
        services: &CatalogServices,
        users: &[Uuid],
    ) -> Result<(), FactoryError> {
        for user in users {
            if self.users.contains_key(user) {
                continue;
            }
            let Some(entity) = services.users.get_user_by_id(*user).await? else {
                tracing::warn!(
                    user_id = %user,
                    "SmartLists: a rule references a user that no longer exists"
                );
                return Err(FactoryError::UserNotFound(user.to_string()));
            };
            self.users.insert(*user, Arc::new(entity));
        }
        Ok(())
    }

    async fn load_providers(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
    ) -> Result<(), FactoryError> {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| self.providers_loaded.insert(*id))
            .collect();
        if !missing.is_empty() {
            self.providers
                .extend(services.catalog.provider_ids(&missing).await?);
        }
        Ok(())
    }

    async fn load_streams(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
    ) -> Result<(), FactoryError> {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| self.streams_loaded.insert(*id))
            .collect();
        if !missing.is_empty() {
            self.streams
                .extend(services.catalog.media_streams(&missing).await?);
        }
        Ok(())
    }

    async fn load_people(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
    ) -> Result<(), FactoryError> {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| self.people_loaded.insert(*id))
            .collect();
        if !missing.is_empty() {
            for (item, credits) in services.catalog.people(&missing).await? {
                self.people.insert(item, categorize_people(&credits));
            }
        }
        Ok(())
    }

    async fn load_user_data(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
        user: Uuid,
    ) -> Result<(), FactoryError> {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| self.user_data_loaded.insert((*id, user)))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for (item, dto) in services
            .user_data
            .get_stored_user_data_batch(&missing, user)
            .await?
        {
            self.user_data.insert((item, user), UserData::from(&dto));
        }
        Ok(())
    }

    /// The user data of `items` for every user, and of the children a
    /// series, season or album aggregates over (and, for next unwatched, a
    /// series' whole episode list).
    async fn load_user_data_aggregates(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
        users: &[Uuid],
        options: &ExtractionOptions,
    ) -> Result<(), FactoryError> {
        let mut sets: Vec<(Uuid, ChildSet)> = Vec::new();
        for id in items {
            let item = &self.items[id];
            match item.kind {
                Some(BaseItemKind::Series) => sets.push((*id, ChildSet::SeriesEpisodes)),
                Some(BaseItemKind::Season) => sets.push((*id, ChildSet::SeasonEpisodes)),
                Some(BaseItemKind::MusicAlbum) => sets.push((*id, ChildSet::AlbumTracks)),
                Some(BaseItemKind::Episode) if options.has(ExtractionGroup::NEXT_UNWATCHED) => {
                    if let Some(series) = parse_guid(item.row.series_id.as_deref()) {
                        sets.push((series, ChildSet::SeriesEpisodesWithMissing));
                    }
                }
                _ => {}
            }
        }
        for user in users {
            self.load_user_data(services, items, *user).await?;
            let children = self.load_children(services, &sets, *user).await?;
            self.load_user_data(services, &children, *user).await?;
        }
        Ok(())
    }

    /// The visible children of each `(container, set)` for `user`, returning
    /// every child id loaded.
    async fn load_children(
        &mut self,
        services: &CatalogServices,
        sets: &[(Uuid, ChildSet)],
        user: Uuid,
    ) -> Result<Vec<Uuid>, FactoryError> {
        let mut by_set: HashMap<ChildSet, Vec<Uuid>> = HashMap::new();
        for (container, set) in sets {
            if !self.children.contains_key(&(*container, user, *set)) {
                by_set.entry(*set).or_default().push(*container);
            }
        }
        let entity = Arc::clone(&self.users[&user]);
        for (set, mut containers) in by_set {
            containers.sort_unstable();
            containers.dedup();
            let pairs = services
                .catalog
                .descendants(&containers, set.kind(), set.exclude_virtual())
                .await?;
            let ids: Vec<Uuid> = pairs
                .iter()
                .filter_map(|(_, row)| Uuid::parse_str(&row.id).ok())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let visible: HashSet<Uuid> = services
                .library
                .visible_ids(&ids, &entity)
                .await?
                .into_iter()
                .collect();
            for container in &containers {
                self.children.entry((*container, user, set)).or_default();
            }
            for (container, row) in pairs {
                if let Some(item) = Item::new(row)
                    && visible.contains(&item.id)
                {
                    let children = self.children.entry((container, user, set)).or_default();
                    if !children.contains(&item.id) {
                        children.push(item.id);
                    }
                    self.items.entry(item.id).or_insert(item);
                }
            }
        }
        Ok(sets
            .iter()
            .filter_map(|(container, set)| self.children.get(&(*container, user, *set)))
            .flatten()
            .copied()
            .collect())
    }

    /// The parents and owners of `items`, transitively, so the ancestor
    /// walk (and `GetCollectionFolders`' climb) reads only the cache.
    async fn load_ancestors(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
    ) -> Result<(), FactoryError> {
        let mut frontier: Vec<Uuid> = items.to_vec();
        // Upstream's depth cap, plus room for an owner hop at each level.
        for _ in 0..=ancestors::MAX_ANCESTOR_DEPTH * 2 {
            let mut next = Vec::new();
            for id in frontier {
                if !self.closed.insert(id) {
                    continue;
                }
                if let Some(item) = self.items.get(&id) {
                    next.extend(item.node.parent_id);
                    next.extend(item.node.owner_id);
                }
            }
            if next.is_empty() {
                break;
            }
            self.load_items(services, &next).await?;
            frontier = next;
        }
        Ok(())
    }

    async fn load_libraries(&mut self, services: &CatalogServices) -> Result<(), FactoryError> {
        if self.libraries.is_some() {
            return Ok(());
        }
        let folders = services.virtual_folders.get_virtual_folders().await?;
        let libraries: Vec<Library> = folders
            .into_iter()
            .map(|folder| Library {
                name: folder.name.unwrap_or_default(),
                id: folder
                    .item_id
                    .as_deref()
                    .and_then(|id| parse_guid(Some(id))),
                locations: folder.locations,
            })
            .collect();
        let ids: Vec<Uuid> = libraries.iter().filter_map(|l| l.id).collect();
        self.load_items(services, &ids).await?;
        self.libraries = Some(libraries);
        Ok(())
    }

    async fn load_box_sets(
        &mut self,
        services: &CatalogServices,
        user: Uuid,
    ) -> Result<(), FactoryError> {
        if self.box_sets.is_none() {
            self.box_sets = Some(services.catalog.containers(ContainerKind::BoxSet).await?);
        }
        if !self.visible_box_sets.contains_key(&user) {
            let ids: Vec<Uuid> = self.box_sets.iter().flatten().map(|c| c.id).collect();
            let visible = services
                .library
                .visible_ids(&ids, &self.users[&user])
                .await?;
            self.visible_box_sets
                .insert(user, visible.into_iter().collect());
        }
        Ok(())
    }

    async fn load_last_episode_air_dates(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
    ) -> Result<(), FactoryError> {
        let series: Vec<Uuid> = items
            .iter()
            .copied()
            .filter(|id| {
                self.items[id].is(BaseItemKind::Series)
                    && !self.last_episode_air_date.contains_key(id)
            })
            .collect();
        if series.is_empty() {
            return Ok(());
        }
        let mut latest: HashMap<Uuid, DateTime<Utc>> = HashMap::new();
        for (series, row) in services
            .catalog
            .descendants(&series, BaseItemKind::Episode, true)
            .await?
        {
            if let Some(premiere) = row.premiere_date {
                let entry = latest.entry(series).or_insert(premiere);
                if premiere > *entry {
                    *entry = premiere;
                }
            }
        }
        for id in series {
            let date = latest.get(&id).map_or(0.0, |d| unix_seconds(Some(*d)));
            self.last_episode_air_date.insert(id, date);
        }
        Ok(())
    }

    fn user_data_of(&self, item: Uuid, user: Uuid) -> Option<&UserData> {
        self.user_data.get(&(item, user))
    }

    fn children_of(&self, container: Uuid, user: Uuid, set: ChildSet) -> &[Uuid] {
        self.children
            .get(&(container, user, set))
            .map_or(&[], Vec::as_slice)
    }

    /// `GetValidSeriesEpisodes`: the series' present episodes visible to the
    /// user with a season above 0 and an episode number.
    fn valid_series_episodes(&self, series: Uuid, user: Uuid) -> Vec<Uuid> {
        self.children_of(series, user, ChildSet::SeriesEpisodes)
            .iter()
            .copied()
            .filter(|id| {
                self.items.get(id).is_some_and(|e| {
                    e.row.parent_index_number.is_some_and(|s| s > 0) && e.row.index_number.is_some()
                })
            })
            .collect()
    }

    /// `CalculatePlaybackStatusForUser`.
    fn playback_status_for(&self, item: &Item, user: Uuid) -> &'static str {
        let played = |ids: &[Uuid]| {
            ids.iter()
                .filter(|id| self.user_data_of(**id, user).is_some_and(|d| d.played))
                .count()
        };
        match item.kind {
            Some(BaseItemKind::Series) => {
                let episodes = self.valid_series_episodes(item.id, user);
                let watched = played(&episodes);
                if episodes.is_empty() || watched == 0 {
                    UNPLAYED
                } else if watched == episodes.len() {
                    PLAYED
                } else {
                    IN_PROGRESS
                }
            }
            Some(BaseItemKind::Season) => {
                let episodes = self.children_of(item.id, user, ChildSet::SeasonEpisodes);
                if episodes.is_empty() {
                    return UNPLAYED;
                }
                let watched = played(episodes);
                let partial = episodes.iter().any(|id| {
                    self.user_data_of(*id, user)
                        .is_some_and(|d| !d.played && d.playback_position_ticks > 0)
                });
                if watched == episodes.len() {
                    PLAYED
                } else if watched > 0 || partial {
                    IN_PROGRESS
                } else {
                    UNPLAYED
                }
            }
            Some(BaseItemKind::MusicAlbum) => {
                let tracks = self.children_of(item.id, user, ChildSet::AlbumTracks);
                let watched = played(tracks);
                if tracks.is_empty() || watched == 0 {
                    UNPLAYED
                } else if watched == tracks.len() {
                    PLAYED
                } else {
                    IN_PROGRESS
                }
            }
            _ => playback_status(self.user_data_of(item.id, user)),
        }
    }

    /// `PopulateUserData`. An item the user never wrote reads as Jellyfin's
    /// empty user data (`GetUserData` never answers null).
    fn populate_user_data(&self, operand: &mut Operand, item: &Item, user: Uuid) {
        let key = user_key(user);
        let data = self
            .user_data_of(item.id, user)
            .copied()
            .unwrap_or_default();
        operand
            .playback_status_by_user
            .insert(key.clone(), self.playback_status_for(item, user).to_owned());
        // `CalculateMinPlayCountFromTracks`.
        let min_play_count = |ids: &[Uuid]| {
            ids.iter()
                .map(|id| self.user_data_of(*id, user).map_or(0, |d| d.play_count))
                .min()
                .unwrap_or(0)
        };
        let play_count = match item.kind {
            Some(BaseItemKind::Season) => {
                min_play_count(self.children_of(item.id, user, ChildSet::SeasonEpisodes))
            }
            Some(BaseItemKind::MusicAlbum) => {
                min_play_count(self.children_of(item.id, user, ChildSet::AlbumTracks))
            }
            _ => data.play_count,
        };
        operand.play_count_by_user.insert(key.clone(), play_count);
        operand
            .rating_by_user
            .insert(key.clone(), data.rating.unwrap_or(-1.0));
        operand
            .is_favorite_by_user
            .insert(key.clone(), data.is_favorite);
        let last_played = |ids: &[Uuid]| {
            if ids.is_empty() {
                -1.0
            } else {
                max_last_played(ids.iter().map(|id| self.user_data_of(*id, user)))
            }
        };
        let last_played = match item.kind {
            Some(BaseItemKind::Series) => last_played(&self.valid_series_episodes(item.id, user)),
            Some(BaseItemKind::Season) => {
                last_played(self.children_of(item.id, user, ChildSet::SeasonEpisodes))
            }
            Some(BaseItemKind::MusicAlbum) => {
                last_played(self.children_of(item.id, user, ChildSet::AlbumTracks))
            }
            _ => data.last_played.map_or(-1.0, |d| unix_seconds(Some(d))),
        };
        operand.last_played_date_by_user.insert(key, last_played);
    }

    /// `SetUserDataFallbacks`: what a list that reads no user data sees.
    fn user_data_fallbacks(operand: &mut Operand, user: Uuid) {
        let key = user_key(user);
        operand
            .playback_status_by_user
            .insert(key.clone(), UNPLAYED.to_owned());
        operand.play_count_by_user.insert(key.clone(), 0);
        operand.rating_by_user.insert(key.clone(), -1.0);
        operand.is_favorite_by_user.insert(key.clone(), false);
        operand.last_played_date_by_user.insert(key, -1.0);
    }

    /// `CalculateNextUnwatchedEpisodeInfo`, memoized per series and user.
    fn next_unwatched_of(
        &mut self,
        series: Uuid,
        user: Uuid,
        include_unwatched_series: bool,
    ) -> Option<NextEpisode> {
        let key = (series, user, include_unwatched_series);
        if let Some(cached) = self.next_unwatched.get(&key) {
            return *cached;
        }
        let mut episodes: Vec<(i32, i32, Uuid, bool)> = self
            .children_of(series, user, ChildSet::SeriesEpisodesWithMissing)
            .iter()
            .filter_map(|id| {
                let row = &self.items.get(id)?.row;
                let season = i32::try_from(row.parent_index_number?).ok()?;
                let episode = i32::try_from(row.index_number?).ok()?;
                let watched = self.user_data_of(*id, user).is_some_and(|d| d.played);
                (season > 0).then_some((season, episode, *id, watched))
            })
            .collect();
        // A stable sort by season, then episode, as LINQ's OrderBy/ThenBy.
        episodes.sort_by_key(|(season, episode, _, _)| (*season, *episode));
        let result = episodes
            .iter()
            .find(|(_, _, _, watched)| !watched)
            .and_then(|(season, episode, id, _)| {
                let none_watched = episodes.iter().all(|(_, _, _, watched)| !watched);
                (include_unwatched_series || !none_watched).then_some(NextEpisode {
                    id: *id,
                    season: *season,
                    episode: *episode,
                })
            });
        self.next_unwatched.insert(key, result);
        result
    }

    /// `ExtractCollections`: the names of the collections the user can see
    /// that hold the item, directly or (up to `depth`) through nested
    /// collections, the list being built left out.
    fn collections_of(
        &mut self,
        item: Uuid,
        user: Uuid,
        options: &ExtractionOptions,
    ) -> Vec<String> {
        let depth = options
            .collection_recursion_depth
            .clamp(0, MAX_COLLECTION_DEPTH);
        let Some(box_sets) = self.box_sets.as_ref() else {
            return Vec::new();
        };
        let visible = self.visible_box_sets.get(&user);
        let direct: HashMap<Uuid, &[Uuid]> = box_sets
            .iter()
            .filter(|c| visible.is_some_and(|v| v.contains(&c.id)))
            .map(|c| (c.id, c.member_ids.as_slice()))
            .collect();
        let members = self
            .collection_members
            .entry((user, depth))
            .or_insert_with(|| {
                direct
                    .keys()
                    .map(|id| {
                        (
                            *id,
                            members_recursive(*id, 0, depth, &HashSet::new(), &direct),
                        )
                    })
                    .collect()
            });
        box_sets
            .iter()
            .filter(|c| members.get(&c.id).is_some_and(|m| m.contains(&item)))
            .filter(|c| !options.origin.as_ref().is_some_and(|o| o.matches(c)))
            .map(|c| c.name.clone())
            .collect()
    }

    /// `ExtractPlaylists`: the names of the playlists the user owns or that
    /// are open to everyone, holding the item, the list being built left out.
    fn playlists_of(&self, item: Uuid, user: Uuid, options: &ExtractionOptions) -> Vec<String> {
        self.playlists
            .iter()
            .flatten()
            .filter(|p| p.owner_user_id == Some(user) || p.open_access)
            .filter(|p| p.member_ids.contains(&item))
            .filter(|p| !options.origin.as_ref().is_some_and(|o| o.matches(p)))
            .map(|p| p.name.clone())
            .collect()
    }

    /// `ExtractLibraryNames`: the names of the item's libraries, by
    /// `GetCollectionFolders` and by path, each once without regard to case.
    fn library_names_of(&self, item: &Item) -> Arc<[String]> {
        let libraries = self.libraries.as_deref().unwrap_or_default();
        let tree = Tree(&self.items, libraries);
        let mut names: Vec<String> = tree
            .collection_folders(&item.node)
            .into_iter()
            .filter_map(|folder| self.items.get(&folder.id))
            .filter_map(|folder| folder.row.name.clone())
            .filter(|name| !name.trim().is_empty())
            .collect();
        let paths = [
            item.node.path.as_deref(),
            item.node.containing_folder_path.as_deref(),
        ];
        names.extend(
            libraries
                .iter()
                .filter(|l| !l.name.trim().is_empty())
                .filter(|l| {
                    l.locations.iter().any(|location| {
                        !location.trim().is_empty()
                            && paths.iter().any(|p| is_path_in_location(*p, location))
                    })
                })
                .map(|l| l.name.clone()),
        );
        let mut seen = HashSet::new();
        names.retain(|name| seen.insert(name.to_lowercase()));
        names.into()
    }

    /// Builds the operand of `item` for `user` from what [`Self::prepare`]
    /// loaded: upstream's `GetMediaType`. `None` when the item was not
    /// loaded (it does not exist).
    pub fn operand(
        &mut self,
        item: Uuid,
        user: Uuid,
        options: &ExtractionOptions,
    ) -> Option<Operand> {
        let item = self.items.get(&item)?.clone();
        let mut operand = Operand::new(item.row.name.clone().unwrap_or_default());
        self.fill_tier_zero(&mut operand, &item);
        self.fill_cheap(&mut operand, &item, options);

        let reads_user_data = options
            .required_groups
            .intersects(ExtractionGroup::USER_DATA | ExtractionGroup::NEXT_UNWATCHED);
        let mut users = vec![user];
        users.extend(options.additional_users());
        users.retain(|u| self.users.contains_key(u));
        if reads_user_data {
            for user in &users {
                self.populate_user_data(&mut operand, &item, *user);
            }
        } else {
            Self::user_data_fallbacks(&mut operand, user);
        }

        self.fill_streams_and_lists(&mut operand, &item, user, options);
        self.fill_parents(&mut operand, &item, &users, options);
        self.fill_series_and_music(&mut operand, &item, &users, options);
        Some(operand)
    }

    /// What every operand carries, whatever the rules read.
    fn fill_tier_zero(&self, operand: &mut Operand, item: &Item) {
        let row = &item.row;
        #[allow(clippy::cast_possible_truncation)] // C# stores the ratings as float
        {
            operand.community_rating = row.community_rating.unwrap_or(0.0) as f32;
            operand.critic_rating = row.critic_rating.unwrap_or(0.0) as f32;
        }
        operand.media_type = row
            .media_type
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "Unknown".to_owned());
        operand.item_type = item_type_name(item);
        operand.official_rating = row.official_rating.clone().unwrap_or_default();
        operand.custom_rating = row.custom_rating.clone().unwrap_or_default();
        if let Some(providers) = self.providers.get(&item.id) {
            let get = |name: &str| providers.get(name).cloned().unwrap_or_default();
            operand.imdb_id = get("Imdb");
            operand.tmdb_id = get("Tmdb");
            operand.tvdb_id = get("Tvdb");
        }
        operand.extra_type = extra_type_name(row);
        if item.is(BaseItemKind::Series) {
            operand.series_status =
                data_value(row, "Status").map_or_else(String::new, |status| match status {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                });
        }
        operand.is_3d = is_video(item.kind) && data_value(row, "Video3DFormat").is_some();
        match item.kind {
            Some(BaseItemKind::Episode) => {
                operand.season_number = number(row.parent_index_number);
                operand.episode_number = number(row.index_number);
            }
            Some(BaseItemKind::Season) => operand.season_number = number(row.index_number),
            Some(BaseItemKind::Audio | BaseItemKind::AudioBook) => {
                operand.track_number = number(row.index_number);
                operand.disc_number = number(row.parent_index_number);
            }
            _ => {}
        }
    }

    /// The cheap groups read off the row (user data aside).
    fn fill_cheap(&self, operand: &mut Operand, item: &Item, options: &ExtractionOptions) {
        let row = &item.row;
        if options.has(ExtractionGroup::ITEM_LISTS) {
            operand.genres.clone_from(&item.node.genres);
            operand.studios.clone_from(&item.node.studios);
            operand.tags.clone_from(&item.node.tags);
        }
        if options.has(ExtractionGroup::DATES) {
            operand.production_year = number(row.production_year).unwrap_or(0);
            operand.date_created = unix_seconds(row.date_created);
            operand.date_last_refreshed = unix_seconds(row.date_last_refreshed);
            operand.date_last_saved = unix_seconds(row.date_last_saved);
            operand.release_date = unix_seconds(row.premiere_date);
        }
        if options.has(ExtractionGroup::SERIES_NAME)
            && let Some(series) = self.series_of(item.id)
        {
            operand.series_name = self
                .items
                .get(&series)
                .and_then(|s| s.row.name.clone())
                .unwrap_or_default();
        }
        if options.has(ExtractionGroup::TEXT_CONTENT) {
            #[allow(clippy::cast_precision_loss)] // TimeSpan.TotalMinutes
            {
                operand.runtime_minutes =
                    row.run_time_ticks.map_or(0.0, |t| t as f64 / 600_000_000.0);
            }
            operand.production_locations = split_pipe(row.production_locations.as_deref());
            operand.overview = row.overview.clone().unwrap_or_default();
        }
        if options.has(ExtractionGroup::FILE_INFO) {
            operand.date_modified = unix_seconds(row.date_modified);
            operand.folder_path = item.node.containing_folder_path.clone().unwrap_or_default();
            operand.file_name = file_name(row.path.as_deref());
        }
    }

    /// Streams, people, collections, playlists and libraries.
    fn fill_streams_and_lists(
        &mut self,
        operand: &mut Operand,
        item: &Item,
        user: Uuid,
        options: &ExtractionOptions,
    ) {
        let streams = self.streams.get(&item.id).map_or(&[][..], Vec::as_slice);
        if options.has(ExtractionGroup::AUDIO_LANGUAGES) {
            extract_languages(operand, streams);
        }
        if options.has(ExtractionGroup::AUDIO_QUALITY) {
            extract_audio_quality(operand, streams);
        }
        if options.has(ExtractionGroup::VIDEO_QUALITY)
            && matches!(
                operand.item_type.as_str(),
                "Movie" | "Episode" | "MusicVideo" | "Video"
            )
        {
            extract_video_quality(operand, streams);
        }
        if options.has(ExtractionGroup::PEOPLE)
            && let Some(people) = self.people.get(&item.id)
        {
            operand.people = people.clone();
        }
        if options.has(ExtractionGroup::COLLECTIONS) {
            operand.collections = self.collections_of(item.id, user, options);
        }
        if options.has(ExtractionGroup::PLAYLISTS) {
            operand.playlists = self.playlists_of(item.id, user, options);
        }
        // `ExternalList` stays empty until the external lists are ported
        // (an open work item of the module).
        if options.has(ExtractionGroup::LIBRARY_INFO) {
            operand.library_names = self.library_names_of(item);
            operand.library_name = operand.library_names.join("; ");
        }
    }

    /// The values inherited from ancestors, and whether one is a favorite.
    fn fill_parents(
        &mut self,
        operand: &mut Operand,
        item: &Item,
        users: &[Uuid],
        options: &ExtractionOptions,
    ) {
        let libraries = self.libraries.as_deref().unwrap_or_default();
        if options.required_groups.intersects(
            ExtractionGroup::PARENT_TAGS
                | ExtractionGroup::PARENT_STUDIOS
                | ExtractionGroup::PARENT_GENRES,
        ) {
            let values = ancestors::resolve(
                &item.node,
                &Tree(&self.items, libraries),
                &mut self.ancestor_values,
            );
            if options.has(ExtractionGroup::PARENT_TAGS) {
                operand.parent_tags = Arc::clone(&values.tags);
            }
            if options.has(ExtractionGroup::PARENT_STUDIOS) {
                operand.parent_studios = Arc::clone(&values.studios);
            }
            if options.has(ExtractionGroup::PARENT_GENRES) {
                operand.parent_genres = Arc::clone(&values.genres);
                operand.parent_album_genres = Arc::clone(&values.album_genres);
            }
        }
        if options.has(ExtractionGroup::PARENT_FAVORITE) {
            let ancestor_ids = ancestors::resolve_ancestors(
                &item.node,
                &Tree(&self.items, libraries),
                &mut self.ancestor_ids,
            );
            for user in users {
                let favorite = ancestor_ids
                    .iter()
                    .any(|id| self.user_data_of(*id, *user).is_some_and(|d| d.is_favorite));
                operand
                    .parent_is_favorite_by_user
                    .insert(user_key(*user), favorite);
            }
        }
    }

    /// Audio metadata, the next unwatched episode and a series' last air
    /// date.
    fn fill_series_and_music(
        &mut self,
        operand: &mut Operand,
        item: &Item,
        users: &[Uuid],
        options: &ExtractionOptions,
    ) {
        let row = &item.row;
        if options.has(ExtractionGroup::AUDIO_METADATA)
            && matches!(
                operand.item_type.as_str(),
                "Audio" | "AudioBook" | "MusicVideo" | "MusicAlbum"
            )
        {
            operand.album = row.album.clone().unwrap_or_default();
            let distinct = |value: Option<&str>| {
                let mut list: Vec<String> = Vec::new();
                for name in split_pipe(value) {
                    if !list.contains(&name) {
                        list.push(name);
                    }
                }
                list
            };
            operand.artists = distinct(row.artists.as_deref());
            operand.album_artists = distinct(row.album_artists.as_deref());
        }
        if options.has(ExtractionGroup::NEXT_UNWATCHED)
            && item.is(BaseItemKind::Episode)
            && let (Some(season), Some(episode), Some(series)) = (
                number(row.parent_index_number),
                number(row.index_number),
                parse_guid(row.series_id.as_deref()),
            )
        {
            for user in users {
                let next = self.next_unwatched_of(series, *user, options.include_unwatched_series);
                let is_next = next
                    == Some(NextEpisode {
                        id: item.id,
                        season,
                        episode,
                    });
                operand
                    .next_unwatched_by_user
                    .insert(user_key(*user), is_next);
            }
        }
        if options.has(ExtractionGroup::LAST_EPISODE_AIR_DATE) && item.is(BaseItemKind::Series) {
            operand.last_episode_air_date = self
                .last_episode_air_date
                .get(&item.id)
                .copied()
                .unwrap_or(0.0);
        }
    }
}

/// `GetContainerMembersRecursive`: a collection's members, and those of the
/// collections nested in it down to `max_depth`, never revisiting one.
fn members_recursive(
    container: Uuid,
    depth: i32,
    max_depth: i32,
    visited: &HashSet<Uuid>,
    direct: &HashMap<Uuid, &[Uuid]>,
) -> HashSet<Uuid> {
    let mut result = HashSet::new();
    if visited.contains(&container) {
        return result;
    }
    let Some(children) = direct.get(&container).filter(|c| !c.is_empty()) else {
        return result;
    };
    let mut visited = visited.clone();
    visited.insert(container);
    for child in *children {
        result.insert(*child);
        if max_depth > 0 && depth < max_depth && direct.contains_key(child) {
            result.extend(members_recursive(
                *child,
                depth + 1,
                max_depth,
                &visited,
                direct,
            ));
        }
    }
    result
}

/// What the orders read beyond the rows (see [`RefreshCache::sort_cache`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SortNeeds {
    /// The series names of episodes (`SeriesName` orders).
    pub series_names: bool,
    /// The media streams (`Resolution`).
    pub streams: bool,
    /// The play counts and last-played dates (`PlayCount`, `LastPlayed`).
    pub user_data: bool,
    /// The series' latest episode premieres (`LastEpisodeAirDate`).
    pub last_episode_air_dates: bool,
    /// How deep box sets' and playlists' children are read (a
    /// child-aggregating order's depth); 0 for none.
    pub container_depth: i32,
}

/// The reads of the list pipeline (`SmartList`), beside the operands.
impl RefreshCache {
    /// Loads the rows of `ids` the cache does not hold yet.
    pub(crate) async fn load_rows(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
    ) -> Result<(), FactoryError> {
        self.load_items(services, ids).await
    }

    /// The row of a loaded item.
    pub(crate) fn row(&self, id: Uuid) -> Option<&BaseItemEntity> {
        self.items.get(&id).map(|item| &item.row)
    }

    /// Every extra's owning series recorded so far
    /// ([`Self::set_extra_owner_series`]).
    pub(crate) fn extra_owner_series(&self) -> &HashMap<Uuid, Uuid> {
        &self.extra_owner_series
    }

    /// The kind of a loaded item.
    pub(crate) fn kind_of(&self, id: Uuid) -> Option<BaseItemKind> {
        self.items.get(&id).and_then(|item| item.kind)
    }

    /// The user's row, loading it.
    ///
    /// # Errors
    /// [`FactoryError::UserNotFound`] when the user does not exist.
    pub(crate) async fn user_entity(
        &mut self,
        services: &CatalogServices,
        user: Uuid,
    ) -> Result<Arc<UserEntity>, FactoryError> {
        self.load_users(services, &[user]).await?;
        Ok(Arc::clone(&self.users[&user]))
    }

    /// Every container of `kind`, whoever may see it.
    pub(crate) async fn all_containers(
        &mut self,
        services: &CatalogServices,
        kind: ContainerKind,
    ) -> Result<&[CatalogContainer], FactoryError> {
        let slot = match kind {
            ContainerKind::BoxSet => &mut self.box_sets,
            ContainerKind::Playlist => &mut self.playlists,
        };
        if slot.is_none() {
            *slot = Some(services.catalog.containers(kind).await?);
        }
        Ok(slot.as_deref().unwrap_or_default())
    }

    /// The box sets `user` sees (`AllCollections`: `InternalItemsQuery(user)
    /// { IncludeItemTypes = [BoxSet] }`).
    pub(crate) async fn visible_box_sets(
        &mut self,
        services: &CatalogServices,
        user: Uuid,
    ) -> Result<Vec<CatalogContainer>, FactoryError> {
        self.load_users(services, &[user]).await?;
        self.load_box_sets(services, user).await?;
        let visible = self.visible_box_sets.get(&user);
        Ok(self
            .box_sets
            .iter()
            .flatten()
            .filter(|c| visible.is_some_and(|v| v.contains(&c.id)))
            .cloned()
            .collect())
    }

    /// The container `id` (a box set or a playlist), if it is one.
    pub(crate) async fn container(
        &mut self,
        services: &CatalogServices,
        id: Uuid,
    ) -> Result<Option<CatalogContainer>, FactoryError> {
        self.load_items(services, &[id]).await?;
        let kind = match self.kind_of(id) {
            Some(BaseItemKind::BoxSet) => ContainerKind::BoxSet,
            Some(BaseItemKind::Playlist) => ContainerKind::Playlist,
            _ => return Ok(None),
        };
        Ok(self
            .all_containers(services, kind)
            .await?
            .iter()
            .find(|c| c.id == id)
            .cloned())
    }

    /// The members of box set or playlist `container` that `user` sees, in
    /// the container's order, their rows loaded (`GetChildren(user, true)`).
    pub(crate) async fn container_children(
        &mut self,
        services: &CatalogServices,
        container: Uuid,
        user: Uuid,
    ) -> Result<Vec<Uuid>, FactoryError> {
        if let Some(children) = self.container_children.get(&(container, user)) {
            return Ok(children.clone());
        }
        let members = self
            .container(services, container)
            .await?
            .map_or_default(|c| c.member_ids);
        let entity = self.user_entity(services, user).await?;
        let visible: HashSet<Uuid> = services
            .library
            .visible_ids(&members, &entity)
            .await?
            .into_iter()
            .collect();
        self.load_items(services, &members).await?;
        let children: Vec<Uuid> = members
            .into_iter()
            .filter(|id| visible.contains(id) && self.items.contains_key(id))
            .collect();
        self.container_children
            .insert((container, user), children.clone());
        Ok(children)
    }

    /// The episodes of `series` that `user` sees, missing ones included
    /// (`GetSeriesEpisodes`), their rows loaded.
    pub(crate) async fn series_episodes(
        &mut self,
        services: &CatalogServices,
        series: Uuid,
        user: Uuid,
    ) -> Result<Vec<Uuid>, FactoryError> {
        self.load_users(services, &[user]).await?;
        // `GetSeriesEpisodes` sets no `IsVirtualItem`: missing episodes stay.
        self.load_children(
            services,
            &[(series, ChildSet::SeriesEpisodesWithMissing)],
            user,
        )
        .await?;
        Ok(self
            .children_of(series, user, ChildSet::SeriesEpisodesWithMissing)
            .to_vec())
    }

    /// The alternate versions of each video of `ids` that has any, their
    /// rows loaded (`GetItemIdsWithAlternateVersions`, then the versions).
    pub(crate) async fn alternate_versions(
        &mut self,
        services: &CatalogServices,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<Uuid>>, FactoryError> {
        let missing: Vec<Uuid> = ids
            .iter()
            .copied()
            .filter(|id| self.alternate_versions_loaded.insert(*id))
            .collect();
        if !missing.is_empty() {
            for (primary, rows) in services.catalog.alternate_versions(&missing).await? {
                let mut versions = Vec::new();
                for row in rows {
                    if let Some(item) = Item::new(row) {
                        if item.id != primary && !versions.contains(&item.id) {
                            versions.push(item.id);
                        }
                        self.items.entry(item.id).or_insert(item);
                    }
                }
                if !versions.is_empty() {
                    self.alternate_versions.insert(primary, versions);
                }
            }
        }
        Ok(ids
            .iter()
            .filter_map(|id| self.alternate_versions.get(id).map(|v| (*id, v.clone())))
            .collect())
    }

    /// What the orders read about `items`, for the list's user and the
    /// all-users orders' `users` (upstream's orders read the same from the
    /// `RefreshCache` and the user data manager).
    pub(crate) async fn sort_cache(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
        list_user: Uuid,
        users: &[Uuid],
        needs: SortNeeds,
    ) -> Result<super::orders::SortCache, FactoryError> {
        let mut cache = super::orders::SortCache::default();
        if needs.series_names {
            let series: Vec<Uuid> = items
                .iter()
                .filter_map(|id| self.row(*id).and_then(episode_series_id))
                .collect();
            self.load_items(services, &series).await?;
            for id in series {
                if let Some(row) = self.row(id) {
                    if let Some(name) = &row.name {
                        cache.series_names.insert(id, name.clone());
                    }
                    if let Some(sort) = &row.sort_name {
                        cache.series_sort_names.insert(id, sort.clone());
                    }
                }
            }
        }
        if needs.streams {
            self.load_streams(services, items).await?;
            for id in items {
                if let Some(streams) = self.streams.get(id) {
                    cache.media_streams.insert(*id, streams.clone());
                }
            }
        }
        if needs.last_episode_air_dates {
            self.load_last_episode_air_dates(services, items).await?;
            for id in items {
                if let Some(date) = self.last_episode_air_date.get(id) {
                    cache.last_episode_air_dates.insert(*id, *date);
                }
            }
        }
        if needs.user_data {
            self.load_aggregation_children(services, items).await?;
            let mut read: Vec<Uuid> = items.to_vec();
            for id in items {
                if let Some(children) = self.aggregation_children.get(id) {
                    cache.aggregation_children.insert(*id, children.clone());
                    read.extend(children.iter().copied());
                }
            }
            let mut every_user = vec![list_user];
            every_user.extend(users.iter().copied().filter(|u| *u != list_user));
            for user in every_user {
                self.load_user_data(services, &read, user).await?;
                for id in &read {
                    if let Some(data) = self.user_data.get(&(*id, user)) {
                        cache.user_data.insert(
                            (*id, user),
                            super::orders::SortUserData {
                                play_count: data.play_count,
                                last_played_date: data.last_played,
                            },
                        );
                    }
                }
            }
        }
        if needs.container_depth > 0 {
            self.fill_container_children(
                services,
                items,
                list_user,
                needs.container_depth,
                &mut cache,
            )
            .await?;
        }
        Ok(cache)
    }

    /// The rows of each box set's and playlist's children among `items`,
    /// breadth-first to `depth` (a child-aggregating order's depth).
    async fn fill_container_children(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
        list_user: Uuid,
        depth: i32,
        cache: &mut super::orders::SortCache,
    ) -> Result<(), FactoryError> {
        let mut frontier: Vec<Uuid> = items
            .iter()
            .copied()
            .filter(|id| {
                matches!(
                    self.kind_of(*id),
                    Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
                )
            })
            .collect();
        let mut seen: HashSet<Uuid> = HashSet::new();
        for _ in 0..depth.clamp(0, MAX_COLLECTION_DEPTH) {
            let mut next = Vec::new();
            for container in frontier {
                if !seen.insert(container) {
                    continue;
                }
                let children = self
                    .container_children(services, container, list_user)
                    .await?;
                let rows: Vec<BaseItemEntity> = children
                    .iter()
                    .filter_map(|id| self.row(*id).cloned())
                    .collect();
                next.extend(children.iter().copied().filter(|id| {
                    matches!(
                        self.kind_of(*id),
                        Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
                    )
                }));
                cache.container_children.insert(container, rows);
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(())
    }

    /// The children of each series, season and album of `items` the orders
    /// aggregate over, for no user in particular
    /// (`OperandFactory.GetAggregationChildren`: a series' or season's present
    /// episodes, an album's tracks).
    async fn load_aggregation_children(
        &mut self,
        services: &CatalogServices,
        items: &[Uuid],
    ) -> Result<(), FactoryError> {
        let mut by_kind: HashMap<(BaseItemKind, bool), Vec<Uuid>> = HashMap::new();
        for id in items {
            if self.aggregation_children.contains_key(id) {
                continue;
            }
            let key = match self.kind_of(*id) {
                Some(BaseItemKind::Series | BaseItemKind::Season) => (BaseItemKind::Episode, true),
                Some(BaseItemKind::MusicAlbum) => (BaseItemKind::Audio, false),
                _ => continue,
            };
            by_kind.entry(key).or_default().push(*id);
        }
        for ((kind, exclude_virtual), containers) in by_kind {
            for container in &containers {
                self.aggregation_children.entry(*container).or_default();
            }
            for (container, row) in services
                .catalog
                .descendants(&containers, kind, exclude_virtual)
                .await?
            {
                if let Some(item) = Item::new(row) {
                    let children = self.aggregation_children.entry(container).or_default();
                    if !children.contains(&item.id) {
                        children.push(item.id);
                    }
                    self.items.entry(item.id).or_insert(item);
                }
            }
        }
        Ok(())
    }
}

/// The cache as the ancestor walk's library.
struct Tree<'a>(&'a HashMap<Uuid, Item>, &'a [Library]);

impl AncestorTree for Tree<'_> {
    fn node(&self, id: Uuid) -> Option<&TreeNode> {
        self.0.get(&id).map(|item| &item.node)
    }

    /// `GetCollectionFolders`: climb to the topmost folder below the
    /// `AggregateFolder`, then the libraries that are it or hold it as a
    /// location (`PhysicalFolderIds`).
    fn collection_folders(&self, anchor: &TreeNode) -> Vec<&TreeNode> {
        let mut top = anchor;
        let mut seen = HashSet::from([top.id]);
        while let Some(parent) = top.parent_id.and_then(|id| self.node(id)) {
            if parent.kind == Some(BaseItemKind::AggregateFolder) || !seen.insert(parent.id) {
                break;
            }
            top = parent;
        }
        let top_path = top.path.as_deref().map(normalize_path);
        self.1
            .iter()
            .filter(|library| {
                library.id == Some(top.id)
                    || top_path.as_ref().is_some_and(|path| {
                        library
                            .locations
                            .iter()
                            .any(|location| normalize_path(location) == *path)
                    })
            })
            .filter_map(|library| library.id.and_then(|id| self.node(id)))
            .collect()
    }

    fn path_libraries(&self, anchor: &TreeNode) -> Vec<&TreeNode> {
        let paths = [
            anchor.path.as_deref(),
            anchor.containing_folder_path.as_deref(),
        ];
        self.1
            .iter()
            .filter(|library| {
                library.locations.iter().any(|location| {
                    !location.trim().is_empty()
                        && paths.iter().any(|p| is_path_in_location(*p, location))
                })
            })
            .filter_map(|library| library.id.and_then(|id| self.node(id)))
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests;
