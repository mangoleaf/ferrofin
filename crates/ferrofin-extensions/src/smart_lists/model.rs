// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The saved smart list: upstream's `Core/Models` (`SmartListDto`,
//! `SmartPlaylistDto`, `SmartCollectionDto`, `ExpressionSet`, `OrderDto`,
//! `SortOption`, `Schedule`, `RandomGroupSelectionDto`, `BumperConfigDto`),
//! `Core/QueryEngine/Expression.cs` and `Core/Enums`, with the JSON shape
//! `System.Text.Json` gives them under `SmartListFileSystem.SharedJsonOptions`
//! (`WriteIndented`, `JsonStringEnumConverter`, member names as declared and
//! matched case-sensitively).
//!
//! A `{data}/smartlists/{id}/config.json` written by the plugin under Jellyfin
//! loads here unchanged, and one written here loads there:
//! - every member is written when upstream writes it: those without
//!   `[JsonIgnore(WhenWritingNull)]` are written as `null` when unset
//!   (`MinItems`, `MaxItems`, `JellyfinCollectionId`, an expression's
//!   `TargetValue`, …), the others are left out;
//! - enums are written by name and read by name (any case) or number;
//!   `Schedule.DayOfWeek` is written as a number (`DayOfWeekAsIntegerConverter`);
//! - a `TimeSpan` is .NET's constant format (`"06:00:00"`, `"1.02:03:04.5000000"`),
//!   a `DateTime` is kept as the text it was read as;
//! - [`to_stj_json`] writes with `System.Text.Json`'s indentation and string
//!   escaping (every character outside ASCII, and `"&'+<>\``, as `\uXXXX`).
//!
//! Divergences, all on input `System.Text.Json` accepts but no version of the
//! plugin writes: an enum number the enum does not define is refused (upstream
//! stores the undefined value), a member given twice is refused (upstream keeps
//! the last), a `Name` of `null` is refused (upstream stores the null and fails
//! later), and the members of an object are written base class first
//! (`System.Text.Json` writes a derived class's own members first), which no
//! reader can tell apart.

use std::fmt;
use std::io;

use indexmap::IndexMap;
use serde::de::{self, Deserializer, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};

// ---- Media types (`Core/Constants/MediaTypes.cs`) ---------------------------------------------

/// Every media type a list may hold, in `MediaTypes.MediaTypeToBaseItemKind`'s
/// order. A name outside it is dropped when a list is read (the `MediaTypes`
/// setter).
pub const MEDIA_TYPES: &[&str] = &[
    "Episode",
    "Movie",
    "Audio",
    "MusicVideo",
    "Video",
    "Photo",
    "Book",
    "AudioBook",
    "Series",
    "Season",
    "MusicAlbum",
    "LiveTvChannel",
    "Collection",
    "Playlist",
];

/// The item kind each media type selects (`MediaTypes.MediaTypeToBaseItemKind`).
#[must_use]
pub fn media_type_kind(media_type: &str) -> Option<ferrofin_model::data::BaseItemKind> {
    use ferrofin_model::data::BaseItemKind;
    Some(match media_type {
        "Episode" => BaseItemKind::Episode,
        "Movie" => BaseItemKind::Movie,
        "Audio" => BaseItemKind::Audio,
        "MusicVideo" => BaseItemKind::MusicVideo,
        "Video" => BaseItemKind::Video,
        "Photo" => BaseItemKind::Photo,
        "Book" => BaseItemKind::Book,
        "AudioBook" => BaseItemKind::AudioBook,
        "Series" => BaseItemKind::Series,
        "Season" => BaseItemKind::Season,
        "MusicAlbum" => BaseItemKind::MusicAlbum,
        "LiveTvChannel" => BaseItemKind::LiveTvChannel,
        "Collection" => BaseItemKind::BoxSet,
        "Playlist" => BaseItemKind::Playlist,
        _ => return None,
    })
}

/// The media types whose items carry video streams
/// (`MediaTypes.VideoStreamCapable`).
pub const VIDEO_STREAM_CAPABLE: &[&str] = &["Movie", "Episode", "MusicVideo", "Video"];

/// The container media type `Collection` (a box set).
pub const MEDIA_TYPE_COLLECTION: &str = "Collection";
/// The container media type `Playlist`.
pub const MEDIA_TYPE_PLAYLIST: &str = "Playlist";

/// Whether `media_type` is a container type (`MediaTypes.IsContainerType`):
/// only a collection may hold one.
#[must_use]
pub fn is_container_type(media_type: &str) -> bool {
    media_type == MEDIA_TYPE_COLLECTION || media_type == MEDIA_TYPE_PLAYLIST
}

/// The `MediaTypes` setter: known names only, each once, in their order.
fn sanitize_media_types(source: Vec<Option<String>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for media_type in source.into_iter().flatten() {
        if MEDIA_TYPES.contains(&media_type.as_str()) && !out.contains(&media_type) {
            out.push(media_type);
        }
    }
    out
}

fn media_types<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let source = Option::<Vec<Option<String>>>::deserialize(deserializer)?;
    Ok(sanitize_media_types(source.unwrap_or_default()))
}

// ---- Enums -------------------------------------------------------------------------------------

/// Reads an enum as `JsonStringEnumConverter` does: a name in any case
/// (surrounding spaces ignored), a number, or a number written as text.
fn enum_from_name<T: Copy>(names: &[(&str, T)], text: &str) -> Option<T> {
    let text = text.trim();
    names
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(text))
        .map(|(_, value)| *value)
}

/// Declares an enum `System.Text.Json` writes by name and reads by name or
/// number, each variant at its C# value.
macro_rules! json_enum {
    (
        $(#[$meta:meta])*
        $name:ident { $( $(#[$vmeta:meta])* $variant:ident = $value:literal ),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl $name {
            /// Every variant with its name.
            pub const NAMES: &'static [(&'static str, $name)] =
                &[ $( (stringify!($variant), $name::$variant) ),+ ];

            /// The C# name.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self { $( $name::$variant => stringify!($variant) ),+ }
            }

            /// The C# value.
            #[must_use]
            pub const fn value(self) -> i64 {
                match self { $( $name::$variant => $value ),+ }
            }

            /// The variant with the C# value `value`.
            #[must_use]
            pub fn from_value(value: i64) -> Option<Self> {
                match value { $( $value => Some($name::$variant), )+ _ => None }
            }

            /// The variant `text` names (any case) or numbers.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                enum_from_name(Self::NAMES, text)
                    .or_else(|| text.trim().parse::<i64>().ok().and_then(Self::from_value))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.name())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct EnumVisitor;
                impl Visitor<'_> for EnumVisitor {
                    type Value = $name;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(f, "a {} name or number", stringify!($name))
                    }
                    fn visit_str<E: de::Error>(self, text: &str) -> Result<$name, E> {
                        $name::parse(text).ok_or_else(|| {
                            E::custom(format!(
                                "'{text}' is not a {} value",
                                stringify!($name)
                            ))
                        })
                    }
                    fn visit_i64<E: de::Error>(self, value: i64) -> Result<$name, E> {
                        $name::from_value(value).ok_or_else(|| {
                            E::custom(format!(
                                "{value} is not a {} value",
                                stringify!($name)
                            ))
                        })
                    }
                    fn visit_u64<E: de::Error>(self, value: u64) -> Result<$name, E> {
                        i64::try_from(value)
                            .map_err(|_| E::custom("number out of range"))
                            .and_then(|v| self.visit_i64(v))
                    }
                }
                deserializer.deserialize_any(EnumVisitor)
            }
        }
    };
}

json_enum! {
    /// `SmartListType`: what a list makes in Jellyfin.
    #[derive(Default)]
    SmartListType {
        /// A playlist per user.
        #[default]
        Playlist = 0,
        /// A server-wide collection (box set).
        Collection = 1,
    }
}

json_enum! {
    /// `AutoRefreshMode`: which library changes refresh a list by themselves.
    #[derive(Default)]
    AutoRefreshMode {
        /// Manual (and scheduled) refreshes only.
        #[default]
        Never = 0,
        /// Items added, removed or changed in the library.
        OnLibraryChanges = 1,
        /// Every change, playback state included.
        OnAllChanges = 2,
    }
}

json_enum! {
    /// `ScheduleTrigger`: when a schedule fires.
    #[derive(Default)]
    ScheduleTrigger {
        /// Explicitly no schedule.
        #[default]
        None = 0,
        /// Once a day at `Time`.
        Daily = 1,
        /// Once a week on `DayOfWeek` at `Time`.
        Weekly = 2,
        /// Once a month on `DayOfMonth` at `Time`.
        Monthly = 3,
        /// Every `Interval`.
        Interval = 4,
        /// Once a year on `Month`/`DayOfMonth` at `Time`.
        Yearly = 5,
    }
}

json_enum! {
    /// `RefreshTriggerType`: what started a refresh.
    RefreshTriggerType {
        /// A user or the API (the routes, refresh-all).
        Manual = 0,
        /// A library or user-data change.
        Auto = 1,
        /// A refresh or visibility schedule.
        Scheduled = 2,
    }
}

json_enum! {
    /// `ScheduleAction`: what a visibility schedule does.
    ScheduleAction {
        /// Enables the list.
        Enable = 0,
        /// Disables the list.
        Disable = 1,
    }
}

json_enum! {
    /// Jellyfin's `SortOrder` (`Jellyfin.Database.Implementations.Enums`).
    SortOrder {
        /// Smallest first.
        Ascending = 0,
        /// Largest first.
        Descending = 1,
    }
}

json_enum! {
    /// `RuleLogic`: how the rules of a group combine.
    RuleLogic {
        /// Every rule must match.
        And = 0,
        /// Any rule may match.
        Or = 1,
    }
}

json_enum! {
    /// `UserAgentMode`: the `User-Agent` of external list requests.
    #[derive(Default)]
    UserAgentMode {
        /// The plugin's own.
        #[default]
        Default = 0,
        /// The admin's browser's, captured on every page load.
        AutoClone = 1,
        /// The admin's browser's, captured once.
        Clone = 2,
        /// `CustomUserAgent`.
        Custom = 3,
    }
}

json_enum! {
    /// .NET's `DayOfWeek`. A schedule writes it as its number
    /// ([`Schedule::day_of_week`]); the plugin configuration by name.
    #[derive(Default)]
    DayOfWeek {
        /// 0.
        #[default]
        Sunday = 0,
        /// 1.
        Monday = 1,
        /// 2.
        Tuesday = 2,
        /// 3.
        Wednesday = 3,
        /// 4.
        Thursday = 4,
        /// 5.
        Friday = 5,
        /// 6.
        Saturday = 6,
    }
}

/// `DayOfWeekAsIntegerConverter`: written as its number, read from a number
/// 0–6 or a day name (any case); anything else is refused.
mod day_of_week_as_integer {
    use super::{DayOfWeek, Deserialize, Deserializer, Serializer, de};

    #[allow(
        clippy::ref_option,
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's serialize_with signature"
    )]
    pub fn serialize<S: Serializer>(
        value: &Option<DayOfWeek>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(day) => serializer.serialize_i64(day.value()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<DayOfWeek>, D::Error> {
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            None => Ok(None),
            Some(serde_json::Value::Number(n)) => n
                .as_i64()
                .and_then(DayOfWeek::from_value)
                .map(Some)
                .ok_or_else(|| {
                    de::Error::custom(format!(
                        "Invalid DayOfWeek value '{n}'. Must be between 0 (Sunday) and 6 (Saturday)."
                    ))
                }),
            Some(serde_json::Value::String(text)) => {
                DayOfWeek::parse(&text).map(Some).ok_or_else(|| {
                    de::Error::custom(format!(
                        "Unable to convert string '{text}' to DayOfWeek. Expected a day name \
                         (e.g., 'Monday') or numeric value (0-6)."
                    ))
                })
            }
            Some(other) => Err(de::Error::custom(format!(
                "Unable to convert '{other}' to DayOfWeek. Expected a number (0-6) or string day name."
            ))),
        }
    }
}

// ---- TimeSpan ----------------------------------------------------------------------------------

/// .NET ticks (100 ns) per second.
const TICKS_PER_SECOND: i64 = 10_000_000;

/// A .NET `TimeSpan`, in ticks, as `System.Text.Json` writes and reads it:
/// the constant format `[-][d.]hh:mm:ss[.fffffff]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TimeSpan(pub i64);

impl TimeSpan {
    /// `hours`:`minutes`:`seconds`.
    #[must_use]
    pub const fn from_hms(hours: i64, minutes: i64, seconds: i64) -> Self {
        Self(((hours * 60 + minutes) * 60 + seconds) * TICKS_PER_SECOND)
    }

    /// Whole minutes.
    #[must_use]
    pub const fn from_minutes(minutes: i64) -> Self {
        Self::from_hms(0, minutes, 0)
    }

    /// The span in ticks.
    #[must_use]
    pub const fn ticks(self) -> i64 {
        self.0
    }

    /// Reads the constant format, `None` where `System.Text.Json` refuses it.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (negative, rest) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (clock, fraction) = match rest.split_once('.') {
            // `d.hh:mm:ss`: the first dot comes before the first colon.
            Some((days, tail)) if !days.contains(':') => {
                let (clock, fraction) = match tail.split_once('.') {
                    Some((clock, fraction)) => (clock, Some(fraction)),
                    None => (tail, None),
                };
                let days = digits(days, 8)?;
                return Self::assemble(negative, days, clock, fraction);
            }
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (rest, None),
        };
        Self::assemble(negative, 0, clock, fraction)
    }

    fn assemble(negative: bool, days: i64, clock: &str, fraction: Option<&str>) -> Option<Self> {
        let mut parts = clock.split(':');
        let hours = digits(parts.next()?, 2)?;
        let minutes = digits(parts.next()?, 2)?;
        let seconds = digits(parts.next()?, 2)?;
        if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 {
            return None;
        }
        let fraction_ticks = match fraction {
            None => 0,
            Some(f) if !f.is_empty() && f.len() <= 7 && f.bytes().all(|b| b.is_ascii_digit()) => {
                let padded = format!("{f:0<7}");
                padded.parse::<i64>().ok()?
            }
            Some(_) => return None,
        };
        let ticks = (((days * 24 + hours) * 60 + minutes) * 60 + seconds) * TICKS_PER_SECOND
            + fraction_ticks;
        Some(Self(if negative { -ticks } else { ticks }))
    }
}

/// A run of 1 to `max` ASCII digits.
fn digits(text: &str, max: usize) -> Option<i64> {
    (!text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

impl fmt::Display for TimeSpan {
    /// .NET's `TimeSpan.ToString("c")`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let negative = self.0 < 0;
        let ticks = self.0.unsigned_abs();
        let per_second = TICKS_PER_SECOND.unsigned_abs();
        let fraction = ticks % per_second;
        let total_seconds = ticks / per_second;
        let seconds = total_seconds % 60;
        let minutes = total_seconds / 60 % 60;
        let hours = total_seconds / 3600 % 24;
        let days = total_seconds / 86_400;
        if negative {
            f.write_str("-")?;
        }
        if days > 0 {
            write!(f, "{days}.")?;
        }
        write!(f, "{hours:02}:{minutes:02}:{seconds:02}")?;
        if fraction > 0 {
            write!(f, ".{fraction:07}")?;
        }
        Ok(())
    }
}

impl Serialize for TimeSpan {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TimeSpan {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            de::Error::custom(format!(
                "'{text}' is not a TimeSpan ([-][d.]hh:mm:ss[.fffffff])"
            ))
        })
    }
}

// ---- DateTime ----------------------------------------------------------------------------------

/// A .NET `DateTime` member, kept as the ISO 8601 text it was read as so it
/// is written back unchanged (a `DateTime`'s kind decides whether
/// `System.Text.Json` writes `Z`, an offset or neither).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonDateTime(String);

impl JsonDateTime {
    /// `when` as `System.Text.Json` writes a UTC `DateTime`: up to seven
    /// fraction digits, trailing zeros dropped, then `Z`.
    #[must_use]
    pub fn from_utc(when: chrono::DateTime<chrono::Utc>) -> Self {
        let base = when.format("%Y-%m-%dT%H:%M:%S").to_string();
        let ticks = when.timestamp_subsec_nanos() / 100;
        let fraction = format!("{ticks:07}");
        let fraction = fraction.trim_end_matches('0');
        if fraction.is_empty() {
            Self(format!("{base}Z"))
        } else {
            Self(format!("{base}.{fraction}Z"))
        }
    }

    /// The text as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The instant, reading text without an offset as UTC (as the plugin
    /// writes `DateTime.UtcNow`).
    #[must_use]
    pub fn to_utc(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        parse_date_time(&self.0)
    }
}

/// The ISO 8601 profile `System.Text.Json` reads a `DateTime` in: a date, then
/// optionally `T` and hours and minutes, seconds and up to seven fraction
/// digits, then optionally `Z` or an offset.
fn parse_date_time(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    if let Ok(when) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(when.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M%:z"] {
        if let Ok(when) = chrono::DateTime::parse_from_str(text, format) {
            return Some(when.with_timezone(&Utc));
        }
    }
    let naive = text.strip_suffix('Z').unwrap_or(text);
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(when) = NaiveDateTime::parse_from_str(naive, format) {
            return Some(Utc.from_utc_datetime(&when));
        }
    }
    NaiveDate::parse_from_str(naive, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|when| Utc.from_utc_datetime(&when))
}

impl Serialize for JsonDateTime {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for JsonDateTime {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        match parse_date_time(&text) {
            Some(_) => Ok(Self(text)),
            None => Err(de::Error::custom(format!(
                "'{text}' is not an ISO 8601 date"
            ))),
        }
    }
}

/// A `double?` written as .NET writes it: a whole number without `.0`.
mod dotnet_double {
    use super::Serializer;

    #[allow(clippy::ref_option, reason = "serde's serialize_with signature")]
    pub fn serialize<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        // 2^53: every whole number up to it is exact.
        const EXACT: f64 = 9_007_199_254_740_992.0;
        match *value {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "a whole number within 2^53 converts exactly"
            )]
            Some(v) if v.fract() == 0.0 && v.abs() <= EXACT => serializer.serialize_i64(v as i64),
            Some(v) => serializer.serialize_f64(v),
            None => serializer.serialize_none(),
        }
    }
}

// ---- Expressions -------------------------------------------------------------------------------

/// One rule (`Core/QueryEngine/Expression.cs`): a field, an operator and a
/// value, with the per-field options the UI sets.
///
/// `MemberName`, `Operator` and `TargetValue` are its constructor's
/// parameters, so one a document leaves out is `null`, and is written so.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Expression {
    /// The field (`FieldRegistry`).
    pub member_name: Option<String>,
    /// The operator (`Operators`).
    pub operator: Option<String>,
    /// The value compared against, as text.
    pub target_value: Option<String>,
    /// The user whose data a user-specific field reads; none for the list's
    /// user.
    pub user_id: Option<String>,
    /// `NextUnwatched`: also series not started yet.
    pub include_unwatched_series: Option<bool>,
    /// `Collections`: also the episodes of a series in the collection.
    pub include_episodes_within_series: Option<bool>,
    /// Legacy, migration input only ([`SmartCollectionDto`] load).
    pub include_collection_only: Option<bool>,
    /// Legacy, migration input only ([`SmartCollectionDto`] load).
    pub include_playlist_only: Option<bool>,
    /// Legacy; read through [`Expression::include_parent_tags_effective`].
    pub include_parent_series_tags: Option<bool>,
    /// Legacy; read through [`Expression::include_parent_tags_effective`].
    pub include_parent_album_tags: Option<bool>,
    /// `Tags`: only the ancestors' tags.
    pub only_parent_tags: Option<bool>,
    /// Legacy; read through [`Expression::include_parent_studios_effective`].
    pub include_parent_series_studios: Option<bool>,
    /// Legacy; read through [`Expression::include_parent_studios_effective`].
    pub include_parent_album_studios: Option<bool>,
    /// `Studios`: only the ancestors' studios.
    pub only_parent_studios: Option<bool>,
    /// Legacy; read through [`Expression::include_parent_genres_effective`].
    pub include_parent_series_genres: Option<bool>,
    /// Legacy; read through [`Expression::include_parent_genres_effective`].
    pub include_parent_album_genres: Option<bool>,
    /// `Genres`: only the ancestors' genres.
    pub only_parent_genres: Option<bool>,
    /// `Genres`: only the genres of the item's album.
    pub only_album_genres: Option<bool>,
    /// `Tags`: also the ancestors' tags.
    pub include_parent_tags: Option<bool>,
    /// `Studios`: also the ancestors' studios.
    pub include_parent_studios: Option<bool>,
    /// `Genres`: also the ancestors' genres.
    pub include_parent_genres: Option<bool>,
    /// `IsFavorite`: also when an ancestor is a favorite.
    pub include_parent_favorite: Option<bool>,
    /// `IsFavorite`: only the ancestors' flag.
    pub only_parent_favorite: Option<bool>,
    /// `AudioLanguages`: only the default audio stream.
    pub only_default_audio_language: Option<bool>,
    /// `RuntimeMinutes`: the unit of the value.
    pub runtime_unit: Option<String>,
    /// Date fields: an item with no date matches.
    pub include_unknown_dates: Option<bool>,
    /// `Collections`: how deep nested collections are searched.
    pub collection_search_depth: Option<i32>,
}

impl Expression {
    /// A rule `member_name` `operator` `target_value`.
    #[must_use]
    pub fn new(member_name: &str, operator: &str, target_value: &str) -> Self {
        Self {
            member_name: Some(member_name.to_owned()),
            operator: Some(operator.to_owned()),
            target_value: Some(target_value.to_owned()),
            ..Self::default()
        }
    }

    /// The field, `""` when unset.
    #[must_use]
    pub fn member(&self) -> &str {
        self.member_name.as_deref().unwrap_or_default()
    }

    /// Whether the rule reads another user's data (`IsUserSpecific`).
    #[must_use]
    pub fn is_user_specific(&self) -> bool {
        self.user_id.as_deref().is_some_and(|id| !id.is_empty())
    }

    /// The per-user accessor upstream's reflection calls (`UserSpecificField`),
    /// for a user-specific rule on a per-user field.
    #[must_use]
    pub fn user_specific_field(&self) -> Option<&'static str> {
        if !self.is_user_specific() {
            return None;
        }
        Some(match self.member() {
            "PlaybackStatus" | "IsPlayed" => "GetPlaybackStatusByUser",
            "PlayCount" => "GetPlayCountByUser",
            "Rating" => "GetRatingByUser",
            "IsFavorite" => "GetIsFavoriteByUser",
            "NextUnwatched" => "GetNextUnwatchedByUser",
            "LastPlayedDate" => "GetLastPlayedDateByUser",
            _ => return None,
        })
    }

    /// Whether `member_name` is read per user (`IsUserSpecificField`).
    #[must_use]
    pub fn is_user_specific_field(member_name: &str) -> bool {
        matches!(
            member_name,
            "PlaybackStatus"
                | "IsPlayed"
                | "PlayCount"
                | "Rating"
                | "IsFavorite"
                | "NextUnwatched"
                | "LastPlayedDate"
        )
    }

    /// `IncludeParentTagsEffective`: the option or either legacy flag.
    #[must_use]
    pub fn include_parent_tags_effective(&self) -> bool {
        [
            self.include_parent_tags,
            self.include_parent_series_tags,
            self.include_parent_album_tags,
        ]
        .contains(&Some(true))
    }

    /// `IncludeParentStudiosEffective`: the option or either legacy flag.
    #[must_use]
    pub fn include_parent_studios_effective(&self) -> bool {
        [
            self.include_parent_studios,
            self.include_parent_series_studios,
            self.include_parent_album_studios,
        ]
        .contains(&Some(true))
    }

    /// `IncludeParentGenresEffective`: the option or either legacy flag.
    #[must_use]
    pub fn include_parent_genres_effective(&self) -> bool {
        [
            self.include_parent_genres,
            self.include_parent_series_genres,
            self.include_parent_album_genres,
        ]
        .contains(&Some(true))
    }
}

impl Serialize for Expression {
    /// In declaration order: the three constructor members always, every
    /// option only when set, then the computed `IsUserSpecific` (when true)
    /// and `UserSpecificField` (when set).
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("MemberName", &self.member_name)?;
        map.serialize_entry("Operator", &self.operator)?;
        map.serialize_entry("TargetValue", &self.target_value)?;
        macro_rules! optional {
            ($($key:literal => $field:ident),+ $(,)?) => {
                $( if let Some(value) = &self.$field { map.serialize_entry($key, value)?; } )+
            };
        }
        optional! {
            "UserId" => user_id,
            "IncludeUnwatchedSeries" => include_unwatched_series,
            "IncludeEpisodesWithinSeries" => include_episodes_within_series,
            "IncludeCollectionOnly" => include_collection_only,
            "IncludePlaylistOnly" => include_playlist_only,
            "IncludeParentSeriesTags" => include_parent_series_tags,
            "IncludeParentAlbumTags" => include_parent_album_tags,
            "OnlyParentTags" => only_parent_tags,
            "IncludeParentSeriesStudios" => include_parent_series_studios,
            "IncludeParentAlbumStudios" => include_parent_album_studios,
            "OnlyParentStudios" => only_parent_studios,
            "IncludeParentSeriesGenres" => include_parent_series_genres,
            "IncludeParentAlbumGenres" => include_parent_album_genres,
            "OnlyParentGenres" => only_parent_genres,
            "OnlyAlbumGenres" => only_album_genres,
            "IncludeParentTags" => include_parent_tags,
            "IncludeParentStudios" => include_parent_studios,
            "IncludeParentGenres" => include_parent_genres,
            "IncludeParentFavorite" => include_parent_favorite,
            "OnlyParentFavorite" => only_parent_favorite,
            "OnlyDefaultAudioLanguage" => only_default_audio_language,
            "RuntimeUnit" => runtime_unit,
            "IncludeUnknownDates" => include_unknown_dates,
            "CollectionSearchDepth" => collection_search_depth,
        }
        if self.is_user_specific() {
            map.serialize_entry("IsUserSpecific", &true)?;
        }
        if let Some(field) = self.user_specific_field() {
            map.serialize_entry("UserSpecificField", field)?;
        }
        map.end()
    }
}

/// A group of rules evaluated together (`ExpressionSet`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ExpressionSet {
    /// The rules; `null` in some legacy files, and written so.
    pub expressions: Option<Vec<Expression>>,
    /// The most items this group contributes; `null`/0 for no limit.
    pub max_items: Option<i32>,
}

impl Default for ExpressionSet {
    fn default() -> Self {
        Self {
            expressions: Some(Vec::new()),
            max_items: None,
        }
    }
}

impl ExpressionSet {
    /// A group of `rules`.
    #[must_use]
    pub fn of(rules: Vec<Expression>) -> Self {
        Self {
            expressions: Some(rules),
            max_items: None,
        }
    }
}

// ---- Ordering, schedules, options --------------------------------------------------------------

/// One sort (`SortOption`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SortOption {
    /// The order's name (`Name`, `ProductionYear`, …).
    pub sort_by: String,
    /// Its direction.
    pub sort_order: SortOrder,
    /// Round Robin: the field items are grouped by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by_field: Option<String>,
    /// Round Robin: the order inside a group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_group_order: Option<String>,
    /// Round Robin by air date: the window of a block, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_block_window_days: Option<i32>,
}

/// A list's sorting (`OrderDto`): the legacy single `Name`, or `SortOptions`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct OrderDto {
    /// The legacy single order, `"<Order> <Direction>"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The sorts, first first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_options: Option<Vec<SortOption>>,
}

/// One refresh or visibility schedule (`Schedule`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Schedule {
    /// When it fires.
    pub trigger: ScheduleTrigger,
    /// The time of day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<TimeSpan>,
    /// The day of a weekly schedule, written as its number.
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "day_of_week_as_integer"
    )]
    pub day_of_week: Option<DayOfWeek>,
    /// The day of a monthly or yearly schedule (1–31).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_of_month: Option<i32>,
    /// The month of a yearly schedule (1–12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub month: Option<i32>,
    /// The period of an interval schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<TimeSpan>,
    /// A visibility schedule's action; none on a refresh schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<ScheduleAction>,
}

/// Scoping the matches to one random group (`RandomGroupSelectionDto`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct RandomGroupSelectionDto {
    /// Whether it applies.
    pub enabled: bool,
    /// The field the groups are made by.
    pub group_by: Option<String>,
    /// The fewest items a group needs to be picked.
    pub minimum_items: Option<i32>,
}

impl RandomGroupSelectionDto {
    /// `SupportedGroupByFields`.
    pub const SUPPORTED_GROUP_BY_FIELDS: &'static [&'static str] = &[
        "Artists",
        "AlbumArtists",
        "Album",
        "SeriesName",
        "Genres",
        "Studios",
        "Tags",
    ];

    /// `IsSupportedGroupByField`: one of them, any case.
    #[must_use]
    pub fn is_supported_group_by_field(field: Option<&str>) -> bool {
        field.is_some_and(|f| {
            !f.trim().is_empty()
                && Self::SUPPORTED_GROUP_BY_FIELDS
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(f))
        })
    }
}

fn one() -> i32 {
    1
}

fn random() -> String {
    "Random".to_owned()
}

/// Bumpers woven between a playlist's items (`BumperConfigDto`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BumperConfigDto {
    /// The bumper pool's rules.
    #[serde(default = "some_empty")]
    pub expression_sets: Option<Vec<ExpressionSet>>,
    /// The bumper pool's media types.
    #[serde(default = "some_empty")]
    pub media_types: Option<Vec<String>>,
    /// `Random`, `Name` or `ReleaseDate`.
    #[serde(default = "random")]
    pub bumper_order: String,
    /// A break after every this many items.
    #[serde(default = "one")]
    pub interval: i32,
    /// Bumpers per break (1–[`BumperConfigDto::MAX_BREAK_SIZE`]).
    #[serde(default = "one")]
    pub break_size: i32,
    /// Each rule group is its own pool, taking turns.
    #[serde(default)]
    pub alternate_rule_groups: bool,
}

impl BumperConfigDto {
    /// `MaxBreakSize`.
    pub const MAX_BREAK_SIZE: i32 = 10;
}

impl Default for BumperConfigDto {
    fn default() -> Self {
        Self {
            expression_sets: Some(Vec::new()),
            media_types: Some(Vec::new()),
            bumper_order: random(),
            interval: 1,
            break_size: 1,
            alternate_rule_groups: false,
        }
    }
}

#[allow(clippy::unnecessary_wraps, reason = "a serde default")]
fn some_empty<T>() -> Option<Vec<T>> {
    Some(Vec::new())
}

fn yes() -> bool {
    true
}

// ---- The list ----------------------------------------------------------------------------------

/// The members every list has (`SmartListDto`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[allow(clippy::struct_excessive_bools)]
pub struct SmartListCommon {
    /// What the list makes; set from the list's kind when it is read.
    #[serde(default)]
    pub r#type: SmartListType,
    /// The list's id, a GUID (its folder's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The list's name, without the configured prefix and suffix.
    pub name: String,
    /// `config.json` once saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// The owner (a collection's, or a legacy single-user playlist's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// Who created the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_user_id: Option<String>,
    /// The rule groups (any group may match).
    #[serde(default = "some_empty")]
    pub expression_sets: Option<Vec<ExpressionSet>>,
    /// The sorting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<OrderDto>,
    /// The media types candidates are drawn from.
    #[serde(default, deserialize_with = "media_types")]
    pub media_types: Vec<String>,
    /// Also extras (trailers, featurettes, …).
    #[serde(default)]
    pub include_extras: bool,
    /// Containers match by their members.
    #[serde(default)]
    pub match_by_members: bool,
    /// A video matches when an alternate version does.
    #[serde(default)]
    pub match_alternate_versions: bool,
    /// Collections only: matches replaced by the collections holding them.
    #[serde(default)]
    pub group_into_collections: bool,
    /// The fewest matches for the Jellyfin list to exist; `null`/0 for none.
    #[serde(default)]
    pub min_items: Option<i32>,
    /// Legacy, replaced by `MinItems` ([`SmartListCommon::migrate_legacy_fields`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_when_empty: Option<bool>,
    /// Whether the list is refreshed and shown.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The most items.
    #[serde(default)]
    pub max_items: Option<i32>,
    /// The longest total runtime, in minutes.
    #[serde(default)]
    pub max_play_time_minutes: Option<i32>,
    /// Scoping to one random group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub random_group_selection: Option<RandomGroupSelectionDto>,
    /// Which changes refresh the list by themselves.
    #[serde(default)]
    pub auto_refresh: AutoRefreshMode,
    /// The refresh schedules.
    #[serde(default = "some_empty", skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<Schedule>>,
    /// The visibility schedules.
    #[serde(default = "some_empty", skip_serializing_if = "Option::is_none")]
    pub visibility_schedules: Option<Vec<Schedule>>,
    /// When the list was last refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refreshed: Option<JsonDateTime>,
    /// When the list was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_created: Option<JsonDateTime>,
    /// The matches at the last refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_count: Option<i32>,
    /// Their total runtime, in minutes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "dotnet_double::serialize"
    )]
    pub total_runtime_minutes: Option<f64>,
    /// The fields the `Similarity` order compares.
    #[serde(default = "some_empty", skip_serializing_if = "Option::is_none")]
    pub similarity_comparison_fields: Option<Vec<String>>,
    /// Uploaded images: image type → file name in the list's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_images: Option<IndexMap<String, String>>,
    /// Response only: the Jellyfin list's sort name. Never read.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub jellyfin_sort_name: Option<String>,
    /// Response only: the Jellyfin list's name. Never read.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub jellyfin_name: Option<String>,
    /// The Jellyfin list's sort title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_title: Option<String>,
    /// The Jellyfin list's overview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    /// The Jellyfin list's tags; none when not managed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// The Jellyfin list's favorite flag; none when not managed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
}

impl SmartListCommon {
    /// A list called `name` of kind `list_type`, every other member at its
    /// initializer.
    #[must_use]
    pub fn new(list_type: SmartListType, name: &str) -> Self {
        Self {
            r#type: list_type,
            id: None,
            name: name.to_owned(),
            file_name: None,
            user_id: None,
            created_by_user_id: None,
            expression_sets: Some(Vec::new()),
            order: None,
            media_types: Vec::new(),
            include_extras: false,
            match_by_members: false,
            match_alternate_versions: false,
            group_into_collections: false,
            min_items: None,
            hide_when_empty: None,
            enabled: true,
            max_items: None,
            max_play_time_minutes: None,
            random_group_selection: None,
            auto_refresh: AutoRefreshMode::Never,
            schedules: Some(Vec::new()),
            visibility_schedules: Some(Vec::new()),
            last_refreshed: None,
            date_created: None,
            item_count: None,
            total_runtime_minutes: None,
            similarity_comparison_fields: Some(Vec::new()),
            custom_images: None,
            jellyfin_sort_name: None,
            jellyfin_name: None,
            sort_title: None,
            overview: None,
            tags: None,
            favorite: None,
        }
    }

    /// Sets the media types through upstream's setter (known names, once each).
    pub fn set_media_types<I: IntoIterator<Item = S>, S: Into<String>>(&mut self, types: I) {
        self.media_types =
            sanitize_media_types(types.into_iter().map(|t| Some(t.into())).collect());
    }

    /// `MigrateLegacyFields`: `HideWhenEmpty` into `MinItems` (an explicit
    /// `MinItems` wins), and `IsPlayed` rules into `PlaybackStatus` rules.
    pub fn migrate_legacy_fields(&mut self) {
        if let Some(hide) = self.hide_when_empty.take()
            && self.min_items.is_none()
        {
            self.min_items = hide.then_some(1);
        }
        for set in self.expression_sets.iter_mut().flatten() {
            for expression in set.expressions.iter_mut().flatten() {
                if expression.member_name.as_deref() == Some("IsPlayed") {
                    expression.member_name = Some("PlaybackStatus".to_owned());
                    let played = expression.target_value.as_deref() == Some("true");
                    expression.target_value =
                        Some(if played { "Played" } else { "Unplayed" }.to_owned());
                }
            }
        }
    }
}

/// One Jellyfin playlist of a multi-user smart playlist (`UserPlaylistMapping`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserPlaylistMapping {
    /// The user, a GUID without dashes once saved.
    pub user_id: String,
    /// Their Jellyfin playlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_playlist_id: Option<String>,
}

/// A smart playlist (`SmartPlaylistDto`): one Jellyfin playlist per user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SmartPlaylistDto {
    /// The members every list has.
    #[serde(flatten)]
    pub common: SmartListCommon,
    /// The legacy single user's Jellyfin playlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_playlist_id: Option<String>,
    /// Whether the Jellyfin playlists are public.
    #[serde(default)]
    pub public: bool,
    /// One playlist for every user, current and future.
    #[serde(default)]
    pub all_users: bool,
    /// The users and their Jellyfin playlists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_playlists: Option<Vec<UserPlaylistMapping>>,
    /// Bumpers woven between the items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bumpers: Option<BumperConfigDto>,
}

impl SmartPlaylistDto {
    /// A playlist called `name`, every other member at its initializer.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            common: SmartListCommon::new(SmartListType::Playlist, name),
            jellyfin_playlist_id: None,
            public: false,
            all_users: false,
            user_playlists: None,
            bumpers: None,
        }
    }
}

/// A smart collection (`SmartCollectionDto`): one server-wide box set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SmartCollectionDto {
    /// The members every list has.
    #[serde(flatten)]
    pub common: SmartListCommon,
    /// The Jellyfin collection; written as `null` when unset.
    #[serde(default)]
    pub jellyfin_collection_id: Option<String>,
}

impl SmartCollectionDto {
    /// A collection called `name`, every other member at its initializer.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            common: SmartListCommon::new(SmartListType::Collection, name),
            jellyfin_collection_id: None,
        }
    }

    /// `DtoMapper.ToCollectionDto`: the members both kinds share, without
    /// the playlist's own (`MaxPlayTimeMinutes` included: its input is
    /// hidden for collections, so a value carried across would limit a
    /// collection by what its form never showed).
    #[must_use]
    pub fn from_playlist(playlist: SmartPlaylistDto) -> Self {
        let defaults = SmartListCommon::new(SmartListType::Collection, "");
        let mut common = playlist.common;
        common.r#type = SmartListType::Collection;
        common.max_play_time_minutes = defaults.max_play_time_minutes;
        common.hide_when_empty = defaults.hide_when_empty;
        common.jellyfin_sort_name = None;
        common.jellyfin_name = None;
        Self {
            common,
            jellyfin_collection_id: None,
        }
    }
}

/// A playlist or a collection (`SmartListDto` as its converter reads it).
#[derive(Debug, Clone, PartialEq)]
pub enum SmartListDto {
    /// A smart playlist.
    Playlist(SmartPlaylistDto),
    /// A smart collection.
    Collection(SmartCollectionDto),
}

impl SmartListDto {
    /// The members every list has.
    #[must_use]
    pub fn common(&self) -> &SmartListCommon {
        match self {
            Self::Playlist(p) => &p.common,
            Self::Collection(c) => &c.common,
        }
    }

    /// The members every list has, mutably.
    pub fn common_mut(&mut self) -> &mut SmartListCommon {
        match self {
            Self::Playlist(p) => &mut p.common,
            Self::Collection(c) => &mut c.common,
        }
    }

    /// The list's kind.
    #[must_use]
    pub fn list_type(&self) -> SmartListType {
        match self {
            Self::Playlist(_) => SmartListType::Playlist,
            Self::Collection(_) => SmartListType::Collection,
        }
    }

    /// Reads a list as `SmartListDtoJsonConverter` does: the kind from a
    /// `Type` member found in any case (a name in any case or a defined
    /// number), refused when missing or unknown, then the document as that
    /// kind.
    ///
    /// # Errors
    /// The converter's message for a missing or unknown `Type`, or the
    /// reason the document does not read as its kind.
    pub fn from_json_value(value: serde_json::Value) -> Result<Self, ModelError> {
        let list_type = converter_list_type(&value)?;
        Ok(match list_type {
            SmartListType::Collection => {
                Self::Collection(serde_json::from_value(value).map_err(ModelError::Json)?)
            }
            SmartListType::Playlist => {
                Self::Playlist(serde_json::from_value(value).map_err(ModelError::Json)?)
            }
        })
    }
}

impl Serialize for SmartListDto {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Playlist(p) => p.serialize(serializer),
            Self::Collection(c) => c.serialize(serializer),
        }
    }
}

/// Why a document is not a list.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// `SmartListDtoJsonConverter` refused its `Type`.
    #[error("{0}")]
    Type(String),
    /// The document does not read as its kind.
    #[error("{0}")]
    Json(serde_json::Error),
}

/// `SmartListDtoJsonConverter.GetListType`.
fn converter_list_type(root: &serde_json::Value) -> Result<SmartListType, ModelError> {
    let type_value = root
        .as_object()
        .and_then(|members| {
            members
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("Type"))
                .map(|(_, v)| v)
        })
        .ok_or_else(|| {
            ModelError::Type("Smart list JSON is missing required Type property.".to_owned())
        })?;
    match type_value {
        serde_json::Value::String(text) => {
            // `Enum.TryParse` takes a name or a number; a number the enum
            // does not define parses, and is refused as undefined.
            if let Some(list_type) = enum_from_name(SmartListType::NAMES, text) {
                return Ok(list_type);
            }
            if let Ok(number) = text.trim().parse::<i64>() {
                return SmartListType::from_value(number).ok_or_else(|| {
                    ModelError::Type(format!("Smart list Type value '{text}' is not supported."))
                });
            }
        }
        serde_json::Value::Number(number) => {
            if let Some(number) = number.as_i64().filter(|n| i32::try_from(*n).is_ok()) {
                return SmartListType::from_value(number).ok_or_else(|| {
                    ModelError::Type(format!(
                        "Smart list Type value '{number}' is not supported."
                    ))
                });
            }
        }
        _ => {}
    }
    Err(ModelError::Type(
        "Smart list Type must be either a string or numeric SmartListType value.".to_owned(),
    ))
}

// ---- Writing as System.Text.Json does -----------------------------------------------------------

/// `System.Text.Json`'s indented output with its default encoder: two-space
/// indentation, and every character outside printable ASCII, and each of
/// `"&'+<>\``, escaped as `\uXXXX` (upper-case hex; `\n`, `\r`, `\t`, `\b`,
/// `\f` and `\\` keep their short forms).
struct StjFormatter(serde_json::ser::PrettyFormatter<'static>);

impl StjFormatter {
    fn new() -> Self {
        Self(serde_json::ser::PrettyFormatter::with_indent(b"  "))
    }
}

/// Whether `System.Text.Json`'s default encoder escapes `c`.
fn stj_escapes(c: char) -> bool {
    !matches!(c, ' '..='~') || matches!(c, '"' | '&' | '\'' | '+' | '<' | '>' | '\\' | '`')
}

fn write_u_escape<W: ?Sized + io::Write>(writer: &mut W, unit: u16) -> io::Result<()> {
    write!(writer, "\\u{unit:04X}")
}

impl serde_json::ser::Formatter for StjFormatter {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (at, c) in fragment.char_indices() {
            if stj_escapes(c) {
                writer.write_all(&fragment.as_bytes()[start..at])?;
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    write_u_escape(writer, *unit)?;
                }
                start = at + c.len_utf8();
            }
        }
        writer.write_all(&fragment.as_bytes()[start..])
    }

    fn write_char_escape<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        escape: serde_json::ser::CharEscape,
    ) -> io::Result<()> {
        use serde_json::ser::CharEscape;
        match escape {
            CharEscape::Quote => write_u_escape(writer, 0x22),
            CharEscape::ReverseSolidus => writer.write_all(b"\\\\"),
            CharEscape::Solidus => writer.write_all(b"/"),
            CharEscape::Backspace => writer.write_all(b"\\b"),
            CharEscape::FormFeed => writer.write_all(b"\\f"),
            CharEscape::LineFeed => writer.write_all(b"\\n"),
            CharEscape::CarriageReturn => writer.write_all(b"\\r"),
            CharEscape::Tab => writer.write_all(b"\\t"),
            CharEscape::AsciiControl(byte) => write_u_escape(writer, u16::from(byte)),
        }
    }

    // Everything else is the indented layout.
    fn begin_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
}

/// `value` as `JsonSerializer.Serialize(value, SharedJsonOptions)` writes it.
///
/// # Errors
/// When `value` cannot be serialized (a non-finite number).
pub fn to_stj_json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, StjFormatter::new());
    value.serialize(&mut serializer)?;
    Ok(out)
}

/// [`to_stj_json`] as text.
///
/// # Errors
/// As [`to_stj_json`].
pub fn to_stj_string<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    // The formatter writes UTF-8 only.
    to_stj_json(value).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
#[path = "model/tests.rs"]
mod tests;
