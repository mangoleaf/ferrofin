// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The list orders (`Core/Orders/`), the order factory (`OrderFactory`),
//! the multi-sort pipeline (`SmartList.ApplyMultipleOrders` and
//! `ApplySortingCore`) and the count and runtime limits
//! (`SmartList.ApplyLimits`).
//!
//! Upstream's orders read live `BaseItem`s and fetch what they miss; here an
//! order reads the stored row and a [`SortData`] the refresh fills before it
//! sorts. Upstream's `IComparable` keys are a [`SortKey`].
//!
//! Open work item: the round-robin, similarity, rule-block and
//! external-list orders. [`create_order`] names them and reports
//! [`OrderError::NotYetPorted`] until they are ported.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities_media::MediaStream;
use rand::RngExt as _;
use regex::Regex;
use uuid::Uuid;

use super::factory;
use super::model::SortOption;

pub mod natural;

pub use natural::{natural_cmp, natural_cmp_with};

/// Why an order cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OrderError {
    /// A sort upstream offers whose order is not ported yet.
    #[error("the sort '{0}' is not ported yet")]
    NotYetPorted(String),
}

// ---- Sort keys ----

/// A sort key (upstream's `IComparable` keys).
#[derive(Debug, Clone, PartialEq)]
pub enum SortKey {
    /// An integer.
    Int(i64),
    /// A float or double, compared as .NET compares them (`NaN` first).
    Float(f64),
    /// A date (`DateTime`), truncated to its day where it is not the last
    /// sort.
    Date(DateTime<Utc>),
    /// A string under the natural comparer (a `ComparerBackedKey`).
    Natural(String),
    /// A string under the default comparer, the invariant culture.
    Text(String),
    /// Four levels compared in order (`ComparableTuple4`); only the first
    /// counts where it is not the last sort.
    Tuple(Box<[SortKey; 4]>),
}

impl SortKey {
    fn rank(&self) -> u8 {
        match self {
            Self::Int(_) => 0,
            Self::Float(_) => 1,
            Self::Date(_) => 2,
            Self::Natural(_) => 3,
            Self::Text(_) => 4,
            Self::Tuple(_) => 5,
        }
    }

    /// The keys' order. Keys of one sort share a variant; upstream throws on
    /// a mix, here the variant decides.
    #[must_use]
    pub fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => dotnet_float_cmp(*a, *b),
            (Self::Date(a), Self::Date(b)) => a.cmp(b),
            (Self::Natural(a), Self::Natural(b)) => natural_cmp(a, b),
            (Self::Text(a), Self::Text(b)) => ferrofin_util::numeric_collation::invariant_cmp(a, b),
            (Self::Tuple(a), Self::Tuple(b)) => a
                .iter()
                .zip(b.iter())
                .map(|(x, y)| x.compare(y))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    /// The key where it is not the last sort: a date to its day, a tuple to
    /// its first level, so the next sort decides what they tie on.
    #[must_use]
    pub fn simplified(self) -> Self {
        match self {
            Self::Date(date) => Self::Date(day_of(date)),
            Self::Tuple(levels) => {
                let [first, ..] = *levels;
                first
            }
            other => other,
        }
    }

    fn tuple(a: Self, b: Self, c: Self, d: Self) -> Self {
        Self::Tuple(Box::new([a, b, c, d]))
    }
}

/// `float.CompareTo` / `double.CompareTo`: `NaN` below every number.
fn dotnet_float_cmp(a: f64, b: f64) -> Ordering {
    match a.partial_cmp(&b) {
        Some(order) => order,
        None => match (a.is_nan(), b.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            _ => Ordering::Greater,
        },
    }
}

/// `DateTime.MinValue`.
#[must_use]
pub fn date_min() -> DateTime<Utc> {
    DateTime::from_timestamp(-62_135_596_800, 0).unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// A date's day (`DateTime.Date`).
fn day_of(date: DateTime<Utc>) -> DateTime<Utc> {
    date.date_naive().and_time(chrono::NaiveTime::MIN).and_utc()
}

/// `DateTime.Date.Ticks`.
fn day_ticks(date: DateTime<Utc>) -> i64 {
    (i64::from(date.num_days_from_ce()) - 1) * 864_000_000_000
}

/// `Guid.GetHashCode`: the XOR of its four 32-bit words in .NET's layout.
#[must_use]
pub fn dotnet_guid_hash(id: Uuid) -> i32 {
    let bytes = id.to_bytes_le();
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| i32::from_le_bytes(*word))
        .fold(0, |hash, word| hash ^ word)
}

// ---- What the orders read ----

/// One user's play data for an item, as the orders read it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SortUserData {
    /// `PlayCount`.
    pub play_count: i32,
    /// `LastPlayedDate`.
    pub last_played_date: Option<DateTime<Utc>>,
}

/// What the orders read beyond the row: upstream's `RefreshCache` entries
/// and user data, loaded before the sort.
pub trait SortData: Send + Sync {
    /// A series' name (`SeriesNameById`).
    fn series_name(&self, series: Uuid) -> Option<&str>;
    /// A series' sort name (`SeriesSortNameById`).
    fn series_sort_name(&self, series: Uuid) -> Option<&str>;
    /// A series' latest episode premiere, Unix seconds
    /// (`LastEpisodeAirDateById`).
    fn last_episode_air_date(&self, item: Uuid) -> Option<f64>;
    /// An item's media streams.
    fn media_streams(&self, item: Uuid) -> Option<&[MediaStream]>;
    /// A user's data for an item; `None` when there is no row.
    fn user_data(&self, item: Uuid, user: Uuid) -> Option<SortUserData>;
    /// The episodes or tracks a series, season or album aggregates over,
    /// unfiltered by visibility (`GetAggregationChildren`).
    fn aggregation_children(&self, container: Uuid) -> Option<&[Uuid]>;
    /// A box set's or playlist's children (`CollectionChildItems`,
    /// `PlaylistChildItems`).
    fn container_children(&self, container: Uuid) -> Option<&[BaseItemEntity]>;
}

fn _assert_object_safe(_: &dyn SortData) {}

/// A [`SortData`] held in maps.
#[derive(Debug, Clone, Default)]
pub struct SortCache {
    /// Series id → name.
    pub series_names: HashMap<Uuid, String>,
    /// Series id → sort name.
    pub series_sort_names: HashMap<Uuid, String>,
    /// Series id → latest episode premiere (Unix seconds).
    pub last_episode_air_dates: HashMap<Uuid, f64>,
    /// Item id → media streams.
    pub media_streams: HashMap<Uuid, Vec<MediaStream>>,
    /// `(item, user)` → play data.
    pub user_data: HashMap<(Uuid, Uuid), SortUserData>,
    /// Container id → aggregated children.
    pub aggregation_children: HashMap<Uuid, Vec<Uuid>>,
    /// Box set or playlist id → children.
    pub container_children: HashMap<Uuid, Vec<BaseItemEntity>>,
}

impl SortData for SortCache {
    fn series_name(&self, series: Uuid) -> Option<&str> {
        self.series_names.get(&series).map(String::as_str)
    }

    fn series_sort_name(&self, series: Uuid) -> Option<&str> {
        self.series_sort_names.get(&series).map(String::as_str)
    }

    fn last_episode_air_date(&self, item: Uuid) -> Option<f64> {
        self.last_episode_air_dates.get(&item).copied()
    }

    fn media_streams(&self, item: Uuid) -> Option<&[MediaStream]> {
        self.media_streams.get(&item).map(Vec::as_slice)
    }

    fn user_data(&self, item: Uuid, user: Uuid) -> Option<SortUserData> {
        self.user_data.get(&(item, user)).copied()
    }

    fn aggregation_children(&self, container: Uuid) -> Option<&[Uuid]> {
        self.aggregation_children.get(&container).map(Vec::as_slice)
    }

    fn container_children(&self, container: Uuid) -> Option<&[BaseItemEntity]> {
        self.container_children.get(&container).map(Vec::as_slice)
    }
}

/// Who a sort runs for and what it reads. Without data the user-data orders
/// leave the items as they are (upstream's missing `IUserDataManager`), and
/// the cache-backed keys read nothing (a missing `RefreshCache`).
#[derive(Clone, Copy, Default)]
pub struct SortContext<'a> {
    /// The list's user.
    pub user: Option<Uuid>,
    /// The loaded sort data.
    pub data: Option<&'a dyn SortData>,
}

// ---- Row readers (`OrderUtilities`) ----

fn kind(row: &BaseItemEntity) -> Option<BaseItemKind> {
    BaseItemKind::from_stored_type_name(&row.type_)
}

fn row_id(row: &BaseItemEntity) -> Uuid {
    Uuid::parse_str(&row.id).unwrap_or_default()
}

fn is_episode(row: &BaseItemEntity) -> bool {
    kind(row) == Some(BaseItemKind::Episode)
}

fn name(row: &BaseItemEntity) -> &str {
    row.name.as_deref().unwrap_or_default()
}

fn sort_name(row: &BaseItemEntity) -> Option<&str> {
    row.sort_name.as_deref().filter(|s| !s.is_empty())
}

/// `GetReleaseDate`: the premiere date, `MinValue` when unset.
fn release_date(row: &BaseItemEntity) -> DateTime<Utc> {
    row.premiere_date
        .filter(|d| *d != date_min())
        .unwrap_or_else(date_min)
}

/// `GetSeasonNumber`: an episode's `ParentIndexNumber`, else 0.
fn season_number(row: &BaseItemEntity) -> i64 {
    if is_episode(row) {
        row.parent_index_number.unwrap_or(0)
    } else {
        0
    }
}

/// `GetEpisodeNumber`: an episode's `IndexNumber`, else 0.
fn episode_number(row: &BaseItemEntity) -> i64 {
    if is_episode(row) {
        row.index_number.unwrap_or(0)
    } else {
        0
    }
}

/// `GetDiscNumber`: `ParentIndexNumber`.
fn disc_number(row: &BaseItemEntity) -> i64 {
    row.parent_index_number.unwrap_or(0)
}

/// `GetTrackNumber`: `IndexNumber`.
fn track_number(row: &BaseItemEntity) -> i64 {
    row.index_number.unwrap_or(0)
}

fn date_created(row: &BaseItemEntity) -> DateTime<Utc> {
    row.date_created.unwrap_or_else(date_min)
}

/// `CommunityRating ?? 0`, a `float`.
#[allow(clippy::cast_possible_truncation)] // the column holds a .NET float
fn community_rating(row: &BaseItemEntity) -> f64 {
    f64::from(row.community_rating.unwrap_or(0.0) as f32)
}

/// The articles `StripLeadingArticles` removes.
const ARTICLES: &[&str] = &["the"];

/// `OrderUtilities.StripLeadingArticles`: a leading "the " (any case) off
/// the trimmed name.
#[must_use]
pub fn strip_leading_articles(name: &str) -> String {
    if name.trim().is_empty() {
        return name.to_owned();
    }
    let trimmed = name.trim();
    for article in ARTICLES {
        // The articles are ASCII, which no other character folds onto.
        let prefix_len = article.len() + 1;
        if let Some(head) = trimmed.get(..prefix_len)
            && head[..article.len()].eq_ignore_ascii_case(article)
            && head.ends_with(' ')
        {
            return trimmed[prefix_len..].trim_start().to_owned();
        }
    }
    trimmed.to_owned()
}

static AUDIO_AUTO_SORT: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\d+\s+-\s+").ok());
static EPISODE_AUTO_SORT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\d{3,}\s+-\s+\d{4,}\s+-\s+").ok());

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|r| r.is_match(text))
}

/// `NameSortHelper.GetNameSortValue`: the sort name, except a generated
/// one (an audio track's "01 - ", an episode's "001 - 0001 - "), else the
/// name.
#[must_use]
pub fn name_sort_value(row: &BaseItemEntity) -> String {
    if let Some(sort) = sort_name(row) {
        let generated = match kind(row) {
            Some(BaseItemKind::Audio) => matches(&AUDIO_AUTO_SORT, sort),
            Some(BaseItemKind::Episode) => matches(&EPISODE_AUTO_SORT, sort),
            _ => false,
        };
        if !generated {
            return sort.to_owned();
        }
    }
    name(row).to_owned()
}

/// `NameIgnoreArticlesOrder.ComputeNameIgnoreArticlesSortValue`.
#[must_use]
pub fn name_ignore_articles_sort_value(row: &BaseItemEntity) -> String {
    match sort_name(row) {
        Some(sort) if !(is_episode(row) && matches(&EPISODE_AUTO_SORT, sort)) => sort.to_owned(),
        _ => strip_leading_articles(name(row)),
    }
}

/// The `SeriesName` property of the kinds that have one (`IHasSeries`).
fn series_name_property(row: &BaseItemEntity) -> Option<&str> {
    matches!(
        kind(row),
        Some(BaseItemKind::Episode | BaseItemKind::Season)
    )
    .then(|| row.series_name.as_deref().unwrap_or_default())
}

/// An episode's series, when it names one.
fn episode_series(row: &BaseItemEntity) -> Option<Uuid> {
    if !is_episode(row) {
        return None;
    }
    row.series_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
}

/// `SeriesNameOrder.GetSortValue`.
fn series_name_sort_value(row: &BaseItemEntity, data: Option<&dyn SortData>) -> String {
    if let (Some(data), Some(series)) = (data, episode_series(row)) {
        if let Some(name) = data.series_name(series) {
            return name.to_owned();
        }
        if let Some(sort) = data.series_sort_name(series).filter(|s| !s.is_empty()) {
            return sort.to_owned();
        }
    }
    if let Some(sort) = sort_name(row) {
        return sort.to_owned();
    }
    series_name_property(row).unwrap_or_default().to_owned()
}

/// `SeriesNameIgnoreArticlesOrder.ComputeSeriesNameIgnoreArticlesSortValue`.
fn series_name_ignore_articles_sort_value(
    row: &BaseItemEntity,
    data: Option<&dyn SortData>,
) -> String {
    if let (Some(data), Some(series)) = (data, episode_series(row)) {
        if let Some(sort) = data.series_sort_name(series).filter(|s| !s.is_empty()) {
            return sort.to_owned();
        }
        if let Some(name) = data.series_name(series) {
            return strip_leading_articles(name);
        }
    }
    if let Some(sort) = sort_name(row) {
        return sort.to_owned();
    }
    series_name_property(row).map_or_else(String::new, strip_leading_articles)
}

/// `ArtistOrder.GetSortValue`: the first artist of the kinds with artists.
fn first_artist(row: &BaseItemEntity) -> String {
    if !matches!(
        kind(row),
        Some(
            BaseItemKind::Audio
                | BaseItemKind::AudioBook
                | BaseItemKind::MusicAlbum
                | BaseItemKind::MusicVideo
        )
    ) {
        return String::new();
    }
    row.artists
        .as_deref()
        .unwrap_or_default()
        .split('|')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// `MediaStreamHelper.GetMaxVideoHeight` over the loaded streams.
fn max_video_height(row: &BaseItemEntity, data: Option<&dyn SortData>) -> i32 {
    factory::max_video_height(
        data.and_then(|d| d.media_streams(row_id(row)))
            .unwrap_or_default(),
    )
}

// ---- Orders ----

/// Which order (`Order` and its subclasses).
#[derive(Debug, Clone, PartialEq)]
pub enum OrderKind {
    /// `NoOrder`: the input order.
    NoOrder,
    /// `NameOrder`.
    Name,
    /// `NameIgnoreArticlesOrder`.
    NameIgnoreArticles,
    /// `ProductionYearOrder`.
    ProductionYear,
    /// `DateCreatedOrder`.
    DateCreated,
    /// `ReleaseDateOrder`.
    ReleaseDate,
    /// `CommunityRatingOrder`.
    CommunityRating,
    /// `PlayCountOrder`: the list user's plays.
    PlayCount,
    /// `PlayCountTotalOrder`: every aggregate user's plays, summed.
    PlayCountTotal,
    /// `LastPlayedOrder`: the list user's last play.
    LastPlayed,
    /// `LastPlayedTotalOrder`: the latest play of any aggregate user.
    LastPlayedTotal,
    /// `RuntimeOrder`.
    Runtime,
    /// `ResolutionOrder`.
    Resolution,
    /// `SeriesNameOrder`.
    SeriesName,
    /// `SeriesNameIgnoreArticlesOrder`.
    SeriesNameIgnoreArticles,
    /// `AlbumNameOrder`.
    AlbumName,
    /// `ArtistOrder`.
    Artist,
    /// `TrackNumberOrder`.
    TrackNumber,
    /// `SeasonNumberOrder`.
    SeasonNumber,
    /// `EpisodeNumberOrder`.
    EpisodeNumber,
    /// `RandomOrder`.
    Random,
    /// `LastEpisodeAirDateOrder`.
    LastEpisodeAirDate,
    /// `ChildAggregatingOrder`: a box set or playlist sorted by its
    /// children's values.
    ChildAggregating(Box<ChildAggregating>),
}

/// `ChildAggregatingOrder`'s settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildAggregating {
    /// The wrapped order.
    pub inner: Order,
    /// The sort field (`ProductionYear`, `CommunityRating`, `DateCreated`
    /// or `ReleaseDate`).
    pub sort_field: String,
    /// How deep nested containers are walked, 0 to 10.
    pub recursion_depth: i32,
}

/// A sort, with its direction.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    /// Which order.
    pub kind: OrderKind,
    /// Whether it is a `…Desc` order.
    pub descending: bool,
    /// The users an all-users order adds up (`SetAggregateUsers`).
    aggregate_users: Vec<Uuid>,
}

/// The sort names upstream registers but Ferrofin does not port yet.
const NOT_YET_PORTED: &[&str] = &[
    "Similarity Ascending",
    "Similarity Descending",
    "Rule Block Order Ascending",
    "Rule Block Order Descending",
    "External List Order Ascending",
    "External List Order Descending",
    "Round Robin Ascending",
    "Round Robin Descending",
    "Random Round Robin",
    "Shuffled Round Robin",
    "Least Recently Watched Round Robin",
];

/// The directional orders by label, in `OrderMap`'s order.
/// Builds an order's kind.
type KindOf = fn() -> OrderKind;

const DIRECTIONAL: &[(&str, KindOf)] = &[
    ("Name", || OrderKind::Name),
    ("Name (Ignore Articles)", || OrderKind::NameIgnoreArticles),
    ("ProductionYear", || OrderKind::ProductionYear),
    ("DateCreated", || OrderKind::DateCreated),
    ("ReleaseDate", || OrderKind::ReleaseDate),
    ("CommunityRating", || OrderKind::CommunityRating),
    ("PlayCount (owner)", || OrderKind::PlayCount),
    ("PlayCount (all users)", || OrderKind::PlayCountTotal),
    ("LastPlayed (owner)", || OrderKind::LastPlayed),
    ("LastPlayed (all users)", || OrderKind::LastPlayedTotal),
    ("Runtime", || OrderKind::Runtime),
    ("Resolution", || OrderKind::Resolution),
    ("SeriesName", || OrderKind::SeriesName),
    ("SeriesName (Ignore Articles)", || {
        OrderKind::SeriesNameIgnoreArticles
    }),
    ("AlbumName", || OrderKind::AlbumName),
    ("Artist", || OrderKind::Artist),
    ("TrackNumber", || OrderKind::TrackNumber),
    ("SeasonNumber", || OrderKind::SeasonNumber),
    ("EpisodeNumber", || OrderKind::EpisodeNumber),
    ("LastEpisodeAirDate", || OrderKind::LastEpisodeAirDate),
];

/// Every sort name `OrderFactory` registers, the ported ones and the rest.
#[must_use]
pub fn registered_sort_names() -> Vec<String> {
    let mut names: Vec<String> = DIRECTIONAL
        .iter()
        .flat_map(|(label, _)| [format!("{label} Ascending"), format!("{label} Descending")])
        .collect();
    names.push("Random".to_owned());
    names.push("NoOrder".to_owned());
    names.extend(NOT_YET_PORTED.iter().map(|n| (*n).to_owned()));
    names
}

/// The order a sort name names (`OrderFactory.CreateOrder`); `NoOrder` for
/// a name it does not know.
///
/// # Errors
///
/// [`OrderError::NotYetPorted`] for a sort upstream offers that Ferrofin
/// does not port yet.
pub fn create_order(name: Option<&str>) -> Result<Order, OrderError> {
    let name = name.unwrap_or_default();
    if NOT_YET_PORTED.contains(&name) {
        return Err(OrderError::NotYetPorted(name.to_owned()));
    }
    let order = match name {
        "Random" => Order::new(OrderKind::Random, false),
        _ => DIRECTIONAL
            .iter()
            .find_map(|(label, kind)| {
                let direction = name.strip_prefix(label)?;
                match direction {
                    " Ascending" => Some(Order::new(kind(), false)),
                    " Descending" => Some(Order::new(kind(), true)),
                    _ => None,
                }
            })
            .unwrap_or_else(|| Order::new(OrderKind::NoOrder, false)),
    };
    Ok(order)
}

/// Whether the sort has no direction (`OrderFactory.IsDirectionless`).
#[must_use]
pub fn is_directionless(name: Option<&str>) -> bool {
    matches!(
        name.unwrap_or_default(),
        "Random"
            | "Random Round Robin"
            | "Shuffled Round Robin"
            | "Least Recently Watched Round Robin"
            | "NoOrder"
    )
}

/// The fields a child-aggregating sort supports
/// (`ChildAggregatingOrder.SupportedSortFields`).
pub const CHILD_AGGREGATE_FIELDS: &[&str] = &[
    "ProductionYear",
    "CommunityRating",
    "DateCreated",
    "ReleaseDate",
];

/// `ChildAggregatingOrder.IsSupportedSortField`, any case.
#[must_use]
pub fn is_child_aggregate_field(field: &str) -> bool {
    CHILD_AGGREGATE_FIELDS
        .iter()
        .any(|f| ferrofin_util::string_extensions::equals_ordinal_ignore_case(f, field))
}

impl Order {
    /// An order of `kind`.
    #[must_use]
    pub fn new(kind: OrderKind, descending: bool) -> Self {
        Self {
            kind,
            descending,
            aggregate_users: Vec::new(),
        }
    }

    /// `ChildAggregatingOrder(inner, isDescending, sortField, depth)`.
    #[must_use]
    pub fn child_aggregating(inner: Self, descending: bool, sort_field: &str, depth: i32) -> Self {
        Self::new(
            OrderKind::ChildAggregating(Box::new(ChildAggregating {
                inner,
                sort_field: sort_field.to_owned(),
                recursion_depth: depth.clamp(0, 10),
            })),
            descending,
        )
    }

    /// The users an all-users order adds up, each once
    /// (`IAggregateUsersOrder.SetAggregateUsers`).
    pub fn set_aggregate_users(&mut self, users: &[Uuid]) {
        self.aggregate_users.clear();
        for user in users {
            if !user.is_nil() && !self.aggregate_users.contains(user) {
                self.aggregate_users.push(*user);
            }
        }
    }

    /// Whether the order adds up several users (`IAggregateUsersOrder`).
    #[must_use]
    pub fn is_aggregate_users_order(&self) -> bool {
        matches!(
            self.kind,
            OrderKind::PlayCountTotal | OrderKind::LastPlayedTotal
        )
    }

    /// The order's name (`Order.Name`), the sort name it is registered
    /// under.
    #[must_use]
    pub fn name(&self) -> String {
        let label = match &self.kind {
            OrderKind::NoOrder => return "NoOrder".to_owned(),
            OrderKind::Random => return "Random".to_owned(),
            OrderKind::ChildAggregating(child) => {
                return format!("{} (Child Aggregate)", child.inner.name());
            }
            kind => DIRECTIONAL
                .iter()
                .find(|(_, k)| k() == *kind)
                .map_or("", |(label, _)| label),
        };
        let direction = if self.descending {
            "Descending"
        } else {
            "Ascending"
        };
        format!("{label} {direction}")
    }

    /// Whether the pipeline sorts it descending
    /// (`SmartList.IsDescendingOrder`): a child-aggregating order by its own
    /// flag, `Random` and `NoOrder` never.
    #[must_use]
    pub fn is_descending(&self) -> bool {
        match self.kind {
            OrderKind::NoOrder | OrderKind::Random => false,
            _ => self.descending,
        }
    }

    // ---- Keys ----

    /// The item's key for the multi-sort pipeline (`GetSortKey`).
    /// Ascending and descending orders return the same key; the pipeline
    /// applies the direction.
    #[must_use]
    pub fn sort_key(
        &self,
        row: &BaseItemEntity,
        context: &SortContext<'_>,
        random_keys: Option<&HashMap<Uuid, i32>>,
    ) -> SortKey {
        let data = context.data;
        match &self.kind {
            OrderKind::NoOrder => SortKey::Text(name(row).to_owned()),
            OrderKind::Name => SortKey::Natural(name_sort_value(row)),
            OrderKind::NameIgnoreArticles => SortKey::Natural(name_ignore_articles_sort_value(row)),
            OrderKind::ProductionYear => SortKey::Int(row.production_year.unwrap_or(0)),
            OrderKind::DateCreated => SortKey::Date(date_created(row)),
            OrderKind::ReleaseDate => {
                let episode = is_episode(row);
                // Flipped for descending, so episodes still come first.
                let marker = i64::from(episode == self.descending);
                SortKey::tuple(
                    SortKey::Int(day_ticks(release_date(row))),
                    SortKey::Int(marker),
                    SortKey::Int(season_number(row)),
                    SortKey::Int(episode_number(row)),
                )
            }
            OrderKind::CommunityRating => SortKey::Float(community_rating(row)),
            // Without a user upstream's lookup throws and the key falls
            // back, unless an all-users order has its users.
            OrderKind::PlayCount | OrderKind::PlayCountTotal => {
                match self.play_count_value(row, context.user, data) {
                    Some(count) => SortKey::tuple(
                        SortKey::Int(i64::from(count)),
                        SortKey::Date(date_created(row)),
                        SortKey::Int(0),
                        SortKey::Int(0),
                    ),
                    None => SortKey::tuple(
                        SortKey::Int(0),
                        SortKey::Date(date_min()),
                        SortKey::Int(0),
                        SortKey::Int(0),
                    ),
                }
            }
            OrderKind::LastPlayed | OrderKind::LastPlayedTotal => SortKey::Date(
                self.last_played_value(row, context.user, data)
                    .unwrap_or_else(date_min),
            ),
            OrderKind::Runtime => SortKey::Int(row.run_time_ticks.unwrap_or(0)),
            OrderKind::Resolution => SortKey::Int(i64::from(max_video_height(row, data))),
            OrderKind::SeriesName => SortKey::Natural(series_name_sort_value(row, data)),
            OrderKind::SeriesNameIgnoreArticles => {
                SortKey::Natural(series_name_ignore_articles_sort_value(row, data))
            }
            OrderKind::AlbumName => SortKey::Natural(row.album.clone().unwrap_or_default()),
            OrderKind::Artist => SortKey::Natural(first_artist(row)),
            OrderKind::TrackNumber => SortKey::tuple(
                SortKey::Natural(row.album.clone().unwrap_or_default()),
                SortKey::Int(disc_number(row)),
                SortKey::Int(track_number(row)),
                SortKey::Natural(name(row).to_owned()),
            ),
            OrderKind::SeasonNumber => SortKey::tuple(
                SortKey::Int(season_number(row)),
                SortKey::Int(episode_number(row)),
                SortKey::Natural(name(row).to_owned()),
                SortKey::Text(String::new()),
            ),
            OrderKind::EpisodeNumber => SortKey::tuple(
                SortKey::Int(episode_number(row)),
                SortKey::Int(season_number(row)),
                SortKey::Natural(name(row).to_owned()),
                SortKey::Text(String::new()),
            ),
            OrderKind::Random => {
                let id = row_id(row);
                SortKey::Int(i64::from(
                    random_keys
                        .and_then(|keys| keys.get(&id).copied())
                        .unwrap_or_else(|| dotnet_guid_hash(id)),
                ))
            }
            OrderKind::LastEpisodeAirDate => SortKey::Float(
                data.and_then(|d| d.last_episode_air_date(row_id(row)))
                    .unwrap_or(0.0),
            ),
            OrderKind::ChildAggregating(child) => {
                self.child_sort_key(child, row, context, random_keys)
            }
        }
    }

    /// `PlayCountOrder.GetPlayCountFromUserData`, summed over the aggregate
    /// users for an all-users order; `None` where upstream needs the list's
    /// user and has none.
    fn play_count_value(
        &self,
        row: &BaseItemEntity,
        user: Option<Uuid>,
        data: Option<&dyn SortData>,
    ) -> Option<i32> {
        if self.kind == OrderKind::PlayCountTotal && !self.aggregate_users.is_empty() {
            return Some(
                self.aggregate_users
                    .iter()
                    .map(|u| play_count_for_user(row, *u, data))
                    .fold(0, i32::wrapping_add),
            );
        }
        user.map(|user| play_count_for_user(row, user, data))
    }

    /// `LastPlayedOrderBase.GetLastPlayedValue`, the latest over the
    /// aggregate users for an all-users order.
    fn last_played_value(
        &self,
        row: &BaseItemEntity,
        user: Option<Uuid>,
        data: Option<&dyn SortData>,
    ) -> Option<DateTime<Utc>> {
        if self.kind == OrderKind::LastPlayedTotal && !self.aggregate_users.is_empty() {
            return Some(
                self.aggregate_users
                    .iter()
                    .map(|u| last_played_for_user(row, *u, data))
                    .fold(date_min(), DateTime::max),
            );
        }
        user.map(|user| last_played_for_user(row, user, data))
    }

    /// `ChildAggregatingOrder.GetSortKey`.
    fn child_sort_key(
        &self,
        child: &ChildAggregating,
        row: &BaseItemEntity,
        context: &SortContext<'_>,
        random_keys: Option<&HashMap<Uuid, i32>>,
    ) -> SortKey {
        if child.recursion_depth > 0
            && is_collection_or_playlist(row)
            && let Some(data) = context.data
        {
            let mut visited = Vec::new();
            let children = child_items_recursive(row, data, 1, child.recursion_depth, &mut visited);
            if !children.is_empty()
                && let Some(key) =
                    aggregate_child_values(&child.sort_field, self.descending, &children)
            {
                return key;
            }
        }
        child.inner.sort_key(row, context, random_keys)
    }

    // ---- Single-order sort ----

    /// The items in this order alone (`OrderBy` with the user context).
    #[must_use]
    pub fn order_by<'a>(
        &self,
        items: &[&'a BaseItemEntity],
        context: &SortContext<'_>,
    ) -> Vec<&'a BaseItemEntity> {
        let mut sorted = items.to_vec();
        let descending = self.descending;
        let direct = |order: Ordering| if descending { order.reverse() } else { order };
        match &self.kind {
            OrderKind::NoOrder => {}
            OrderKind::Random => {
                let mut rng = rand::rng();
                let mut keyed: Vec<(i32, &BaseItemEntity)> = sorted
                    .iter()
                    .map(|row| (rng.random_range(0..i32::MAX), *row))
                    .collect();
                keyed.sort_by_key(|(key, _)| *key);
                sorted = keyed.into_iter().map(|(_, row)| row).collect();
            }
            OrderKind::ReleaseDate => sorted.sort_by(|a, b| {
                direct(day_of(release_date(a)).cmp(&day_of(release_date(b))))
                    .then_with(|| i32::from(!is_episode(a)).cmp(&i32::from(!is_episode(b))))
                    .then_with(|| direct(season_number(a).cmp(&season_number(b))))
                    .then_with(|| direct(episode_number(a).cmp(&episode_number(b))))
            }),
            OrderKind::SeasonNumber => sorted.sort_by(|a, b| {
                direct(
                    season_number(a)
                        .cmp(&season_number(b))
                        .then_with(|| episode_number(a).cmp(&episode_number(b)))
                        .then_with(|| natural_cmp(name(a), name(b))),
                )
            }),
            OrderKind::EpisodeNumber => sorted.sort_by(|a, b| {
                direct(
                    episode_number(a)
                        .cmp(&episode_number(b))
                        .then_with(|| season_number(a).cmp(&season_number(b)))
                        .then_with(|| natural_cmp(name(a), name(b))),
                )
            }),
            OrderKind::TrackNumber => sorted.sort_by(|a, b| {
                direct(
                    natural_cmp(
                        a.album.as_deref().unwrap_or_default(),
                        b.album.as_deref().unwrap_or_default(),
                    )
                    .then_with(|| disc_number(a).cmp(&disc_number(b)))
                    .then_with(|| track_number(a).cmp(&track_number(b)))
                    .then_with(|| natural_cmp(name(a), name(b))),
                )
            }),
            OrderKind::PlayCount | OrderKind::PlayCountTotal => {
                let (Some(user), Some(data)) = (context.user, context.data) else {
                    tracing::warn!(
                        order = %self.name(),
                        "smart lists: no user data for a play count sort; the items stay unsorted"
                    );
                    return sorted;
                };
                let values: Vec<i32> = sorted
                    .iter()
                    .map(|row| {
                        self.play_count_value(row, Some(user), Some(data))
                            .unwrap_or_default()
                    })
                    .collect();
                sorted = reorder(&sorted, |a, b| {
                    direct(
                        values[a]
                            .cmp(&values[b])
                            .then_with(|| date_created(sorted[a]).cmp(&date_created(sorted[b]))),
                    )
                });
            }
            OrderKind::LastPlayed | OrderKind::LastPlayedTotal => {
                let (Some(user), Some(data)) = (context.user, context.data) else {
                    tracing::warn!(
                        order = %self.name(),
                        "smart lists: no user data for a last played sort; the items stay unsorted"
                    );
                    return sorted;
                };
                let values: Vec<DateTime<Utc>> = sorted
                    .iter()
                    .map(|row| {
                        self.last_played_value(row, Some(user), Some(data))
                            .unwrap_or_else(date_min)
                    })
                    .collect();
                sorted = reorder(&sorted, |a, b| direct(values[a].cmp(&values[b])));
            }
            // Property orders and the child-aggregating wrapper: by key.
            _ => {
                let keys: Vec<SortKey> = sorted
                    .iter()
                    .map(|row| self.sort_key(row, context, None))
                    .collect();
                sorted = reorder(&sorted, |a, b| direct(keys[a].compare(&keys[b])));
            }
        }
        sorted
    }
}

/// The rows stably sorted by `cmp` over their positions.
fn reorder<'a>(
    rows: &[&'a BaseItemEntity],
    mut cmp: impl FnMut(usize, usize) -> Ordering,
) -> Vec<&'a BaseItemEntity> {
    let mut indexed: Vec<usize> = (0..rows.len()).collect();
    indexed.sort_by(|a, b| cmp(*a, *b));
    indexed.into_iter().map(|i| rows[i]).collect()
}

/// One user's play count for an item: the minimum over a container's
/// aggregated children, else the item's own row, 0 without one.
fn play_count_for_user(row: &BaseItemEntity, user: Uuid, data: Option<&dyn SortData>) -> i32 {
    let Some(data) = data else {
        return 0;
    };
    if let Some(children) = aggregation_children(row, data) {
        return children
            .iter()
            .map(|child| data.user_data(*child, user).map_or(0, |d| d.play_count))
            .min()
            .unwrap_or(0);
    }
    data.user_data(row_id(row), user)
        .map_or(0, |d| d.play_count)
}

/// One user's last play of an item: the latest over a container's
/// aggregated children when any was played, else the item's own row
/// (`GetLastPlayedForUser`).
fn last_played_for_user(
    row: &BaseItemEntity,
    user: Uuid,
    data: Option<&dyn SortData>,
) -> DateTime<Utc> {
    let Some(data) = data else {
        return date_min();
    };
    if let Some(latest) = aggregate_last_played_date(row, user, data) {
        return latest;
    }
    last_played_date(data.user_data(row_id(row), user))
}

/// `GetAggregateLastPlayedDate`: the latest play among a container's
/// children, `None` when none was played or it aggregates nothing.
#[must_use]
pub fn aggregate_last_played_date(
    row: &BaseItemEntity,
    user: Uuid,
    data: &dyn SortData,
) -> Option<DateTime<Utc>> {
    let children = aggregation_children(row, data)?;
    let latest = children
        .iter()
        .map(|child| last_played_date(data.user_data(*child, user)))
        .fold(date_min(), DateTime::max);
    (latest != date_min()).then_some(latest)
}

/// `GetLastPlayedDateFromUserData`: the date, `MinValue` when unset.
#[must_use]
pub fn last_played_date(user_data: Option<SortUserData>) -> DateTime<Utc> {
    user_data
        .and_then(|d| d.last_played_date)
        .filter(|d| *d != date_min())
        .unwrap_or_else(date_min)
}

/// A series', season's or album's aggregated children, when it has any
/// (`GetAggregationChildren`, empty counting as none).
fn aggregation_children<'d>(row: &BaseItemEntity, data: &'d dyn SortData) -> Option<&'d [Uuid]> {
    if !matches!(
        kind(row),
        Some(BaseItemKind::Series | BaseItemKind::Season | BaseItemKind::MusicAlbum)
    ) {
        return None;
    }
    data.aggregation_children(row_id(row))
        .filter(|children| !children.is_empty())
}

fn is_collection_or_playlist(row: &BaseItemEntity) -> bool {
    matches!(
        kind(row),
        Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
    )
}

/// `GetChildItemsRecursive`: the direct children, and the children of
/// nested containers down to `max_depth`, each container once.
fn child_items_recursive<'d>(
    row: &BaseItemEntity,
    data: &'d dyn SortData,
    depth: i32,
    max_depth: i32,
    visited: &mut Vec<Uuid>,
) -> Vec<&'d BaseItemEntity> {
    let id = row_id(row);
    if visited.contains(&id) {
        return Vec::new();
    }
    visited.push(id);
    let direct = data.container_children(id).unwrap_or_default();
    let mut all: Vec<&BaseItemEntity> = direct.iter().collect();
    if depth >= max_depth {
        return all;
    }
    for child in direct {
        if is_collection_or_playlist(child) {
            all.extend(child_items_recursive(
                child,
                data,
                depth + 1,
                max_depth,
                visited,
            ));
        }
    }
    all
}

/// `AggregateChildValues`: the earliest (ascending) or latest (descending)
/// child value, `None` when no child has one.
fn aggregate_child_values(
    field: &str,
    descending: bool,
    children: &[&BaseItemEntity],
) -> Option<SortKey> {
    fn pick<T: PartialOrd + Copy>(values: impl Iterator<Item = T>, descending: bool) -> Option<T> {
        values.reduce(|best, v| {
            let better = if descending { v > best } else { v < best };
            if better { v } else { best }
        })
    }
    match field {
        "ProductionYear" => pick(
            children
                .iter()
                .map(|c| c.production_year.unwrap_or(0))
                .filter(|y| *y > 0),
            descending,
        )
        .map(SortKey::Int),
        "CommunityRating" => pick(
            children
                .iter()
                .map(|c| community_rating(c))
                .filter(|r| *r > 0.0),
            descending,
        )
        .map(SortKey::Float),
        "DateCreated" => pick(
            children
                .iter()
                .map(|c| date_created(c))
                .filter(|d| *d > date_min()),
            descending,
        )
        .map(SortKey::Date),
        "ReleaseDate" => pick(
            children
                .iter()
                .map(|c| release_date(c))
                .filter(|d| *d > date_min()),
            descending,
        )
        .map(|date| {
            // After episodes of the same day.
            SortKey::tuple(
                SortKey::Int(day_ticks(date)),
                SortKey::Int(1),
                SortKey::Int(0),
                SortKey::Int(0),
            )
        }),
        _ => {
            tracing::warn!(field, "smart lists: unsupported child aggregate sort field");
            None
        }
    }
}

// ---- The pipeline ----

/// The orders with every supported field wrapped in a child-aggregating
/// order, matched to the sort options by position
/// (`SmartList.WrapOrdersWithChildAggregation`).
#[must_use]
pub fn wrap_orders_with_child_aggregation(
    orders: &[Order],
    sort_options: Option<&[SortOption]>,
    collection_search_depth: i32,
) -> Vec<Order> {
    let Some(options) = sort_options.filter(|o| !o.is_empty()) else {
        return orders.to_vec();
    };
    if collection_search_depth <= 0 || !options.iter().any(|o| is_child_aggregate_field(&o.sort_by))
    {
        return orders.to_vec();
    }
    orders
        .iter()
        .enumerate()
        .map(|(i, order)| match options.get(i) {
            Some(option) if is_child_aggregate_field(&option.sort_by) => Order::child_aggregating(
                order.clone(),
                order.is_descending(),
                &option.sort_by,
                collection_search_depth,
            ),
            _ => order.clone(),
        })
        .collect()
}

/// The items in the list's orders (`SmartList.ApplyMultipleOrders`): one
/// order sorts alone, several through [`apply_sorting_core`].
#[must_use]
pub fn apply_multiple_orders<'a>(
    items: &[&'a BaseItemEntity],
    orders: &[Order],
    sort_options: Option<&[SortOption]>,
    collection_search_depth: i32,
    context: &SortContext<'_>,
) -> Vec<&'a BaseItemEntity> {
    if orders.is_empty() {
        return items.to_vec();
    }
    let effective =
        wrap_orders_with_child_aggregation(orders, sort_options, collection_search_depth);
    tracing::debug!(
        orders = ?effective.iter().map(Order::name).collect::<Vec<_>>(),
        "smart lists: applying the sort"
    );
    if let [single] = effective.as_slice() {
        return single.order_by(items, context);
    }
    apply_sorting_core(items, &effective, context)
}

/// `SmartList.ApplySortingCore`: every item's keys, each but the last
/// [`SortKey::simplified`], compared level by level in each order's
/// direction; a random order's keys are drawn once per sort.
#[must_use]
pub fn apply_sorting_core<'a>(
    items: &[&'a BaseItemEntity],
    orders: &[Order],
    context: &SortContext<'_>,
) -> Vec<&'a BaseItemEntity> {
    if orders.is_empty() || items.is_empty() {
        return items.to_vec();
    }
    let random_keys: Option<HashMap<Uuid, i32>> =
        orders.iter().any(|o| o.kind == OrderKind::Random).then(|| {
            let mut rng = rand::rng();
            items
                .iter()
                .map(|row| (row_id(row), rng.random_range(0..i32::MAX)))
                .collect()
        });
    let last = orders.len() - 1;
    let keys: Vec<Vec<SortKey>> = items
        .iter()
        .map(|row| {
            orders
                .iter()
                .enumerate()
                .map(|(i, order)| {
                    let key = order.sort_key(row, context, random_keys.as_ref());
                    if i < last { key.simplified() } else { key }
                })
                .collect()
        })
        .collect();
    let mut indexed: Vec<usize> = (0..items.len()).collect();
    indexed.sort_by(|a, b| {
        orders
            .iter()
            .enumerate()
            .map(|(level, order)| {
                let order_at_level = keys[*a][level].compare(&keys[*b][level]);
                if order.is_descending() {
                    order_at_level.reverse()
                } else {
                    order_at_level
                }
            })
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
    });
    indexed.into_iter().map(|i| items[i]).collect()
}

// ---- Limits ----

/// The ordered items cut to the item count and the total runtime
/// (`SmartList.ApplyLimits`): 0 means no limit, and an item that would
/// pass the runtime ends the list. An item without a runtime counts 0
/// minutes (upstream's operand fallback reads the same column).
#[must_use]
pub fn apply_limits<'a>(
    items: &[&'a BaseItemEntity],
    max_items: i32,
    max_play_time_minutes: i32,
) -> Vec<&'a BaseItemEntity> {
    let mut limited = Vec::new();
    let mut total_minutes = 0.0;
    for row in items {
        if max_items > 0 && i64::try_from(limited.len()).unwrap_or(i64::MAX) >= i64::from(max_items)
        {
            break;
        }
        let minutes = if max_play_time_minutes > 0 {
            #[allow(clippy::cast_precision_loss)] // TimeSpan.TotalMinutes
            let minutes = row.run_time_ticks.map_or(0.0, |t| t as f64 / 600_000_000.0);
            minutes
        } else {
            0.0
        };
        if max_play_time_minutes > 0 && total_minutes + minutes > f64::from(max_play_time_minutes) {
            break;
        }
        limited.push(*row);
        total_minutes += minutes;
    }
    tracing::debug!(
        items = limited.len(),
        total_minutes,
        max_items,
        max_play_time_minutes,
        "smart lists: limits applied"
    );
    limited
}

#[cfg(test)]
mod tests;
