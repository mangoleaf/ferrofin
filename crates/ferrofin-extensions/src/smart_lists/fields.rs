// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The rule fields: upstream's `FieldRegistry` (every field's type, UI
//! category, extraction group and allowed operators), the operator catalogue
//! (`Core/Constants/Operators.cs`), the resolution table
//! (`Core/Constants/ResolutionTypes.cs`) and `FieldRequirements.Analyze`,
//! which turns a list's rules into the extraction groups the factory fills.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::factory::ExtractionGroup;
use super::model::{Expression, ExpressionSet, RandomGroupSelectionDto};

/// How a field's value is compared (upstream `FieldType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldType {
    /// A string.
    Text,
    /// A number.
    Numeric,
    /// A date, stored as Unix seconds.
    Date,
    /// A flag.
    Boolean,
    /// A list of strings.
    List,
    /// A resolution label (`1080p`), compared by height.
    Resolution,
    /// A display ratio (`16:9`), compared by proportion.
    AspectRatio,
    /// A frame rate.
    Framerate,
    /// A per-user value read through the user's data (`PlaybackStatus`).
    UserData,
    /// `SimilarTo`, scored outside the engine.
    Similarity,
    /// One of a fixed set of values (`ItemType`).
    Simple,
}

/// Every [`FieldType`], in declaration order.
pub const FIELD_TYPES: [FieldType; 11] = [
    FieldType::Text,
    FieldType::Numeric,
    FieldType::Date,
    FieldType::Boolean,
    FieldType::List,
    FieldType::Resolution,
    FieldType::AspectRatio,
    FieldType::Framerate,
    FieldType::UserData,
    FieldType::Similarity,
    FieldType::Simple,
];

/// Where the admin page lists a field (upstream `FieldCategory`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldCategory {
    /// Content.
    Content,
    /// Video.
    Video,
    /// Audio.
    Audio,
    /// Ratings and playback.
    RatingsPlayback,
    /// File.
    File,
    /// Library.
    Library,
    /// People (the single "People" entry).
    People,
    /// The people roles.
    PeopleSubFields,
    /// Collections and lists.
    Collection,
    /// The similarity comparison fields.
    SimilarityComparison,
}

/// Every [`FieldCategory`], in declaration order.
pub const FIELD_CATEGORIES: [FieldCategory; 10] = [
    FieldCategory::Content,
    FieldCategory::Video,
    FieldCategory::Audio,
    FieldCategory::RatingsPlayback,
    FieldCategory::File,
    FieldCategory::Library,
    FieldCategory::People,
    FieldCategory::PeopleSubFields,
    FieldCategory::Collection,
    FieldCategory::SimilarityComparison,
];

/// One field (upstream `FieldMetadata`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldMetadata {
    /// The field, also the operand member the engine reads.
    pub name: &'static str,
    /// The admin page's label.
    pub display_label: &'static str,
    /// How it is compared.
    pub field_type: FieldType,
    /// Where the admin page lists it.
    pub category: FieldCategory,
    /// What the factory must extract for it.
    pub extraction_group: ExtractionGroup,
    /// The operators a rule on it may use.
    pub allowed_operators: &'static [&'static str],
    /// Whether it is read per user (`Get{Name}ByUser`).
    pub is_user_specific: bool,
    /// Whether it is a people role.
    pub is_people_field: bool,
}

impl FieldMetadata {
    /// Whether extracting it is expensive: any of its groups is outside
    /// [`ExtractionGroup::CHEAP`], so the engine filters in two phases.
    #[must_use]
    pub const fn is_expensive(&self) -> bool {
        self.extraction_group.is_expensive()
    }
}

/// `StringOperators`.
pub const STRING_OPERATORS: &[&str] = &[
    "Equal",
    "NotEqual",
    "Contains",
    "NotContains",
    "IsIn",
    "IsNotIn",
    "MatchRegex",
];
/// `MultiValueOperators`.
pub const MULTI_VALUE_OPERATORS: &[&str] = &[
    "Equal",
    "NotEqual",
    "Contains",
    "NotContains",
    "IsIn",
    "IsNotIn",
    "MatchRegex",
];
/// `NumericOperators`.
pub const NUMERIC_OPERATORS: &[&str] = &[
    "Equal",
    "NotEqual",
    "GreaterThan",
    "LessThan",
    "GreaterThanOrEqual",
    "LessThanOrEqual",
];
/// `DateOperators`.
pub const DATE_OPERATORS: &[&str] = &[
    "Equal",
    "NotEqual",
    "After",
    "Before",
    "NewerThan",
    "OlderThan",
    "Weekday",
];
/// `BooleanOperators`.
pub const BOOLEAN_OPERATORS: &[&str] = &["Equal", "NotEqual"];
/// `SimpleOperators`.
pub const SIMPLE_OPERATORS: &[&str] = &["Equal", "NotEqual"];
/// `SimilarityOperators`.
pub const SIMILARITY_OPERATORS: &[&str] = &["Equal", "Contains", "IsIn", "MatchRegex"];
/// `AspectRatioOperators`.
pub const ASPECT_RATIO_OPERATORS: &[&str] = &[
    "Equal",
    "NotEqual",
    "IsIn",
    "IsNotIn",
    "GreaterThan",
    "LessThan",
    "GreaterThanOrEqual",
    "LessThanOrEqual",
    "MatchRegex",
];

/// The operator catalogue, value and label (`Operators.AllOperators`).
pub const ALL_OPERATORS: &[(&str, &str)] = &[
    ("Equal", "equals"),
    ("NotEqual", "not equals"),
    ("Contains", "contains"),
    ("NotContains", "not contains"),
    ("IsIn", "is in"),
    ("IsNotIn", "is not in"),
    ("GreaterThan", "greater than"),
    ("LessThan", "less than"),
    ("GreaterThanOrEqual", "greater than or equal"),
    ("LessThanOrEqual", "less than or equal"),
    ("MatchRegex", "matches regex (.NET syntax)"),
    ("After", "after"),
    ("Before", "before"),
    ("NewerThan", "newer than"),
    ("OlderThan", "older than"),
    ("Weekday", "weekday"),
];

/// The rule fields read from a video version's own file and streams
/// (`FieldRegistry.VersionFields`): what `Operand::with_version_fields`
/// takes from an alternate version.
pub const VERSION_FIELDS: &[&str] = &[
    "FileName",
    "FolderPath",
    "DateModified",
    "RuntimeMinutes",
    "Resolution",
    "AspectRatio",
    "Framerate",
    "VideoCodec",
    "VideoProfile",
    "VideoRange",
    "VideoRangeType",
    "Is3D",
    "AudioLanguages",
    "SubtitleLanguages",
    "AudioBitrate",
    "AudioSampleRate",
    "AudioBitDepth",
    "AudioCodec",
    "AudioProfile",
    "AudioChannels",
];

/// The groups holding a video version's own file and stream fields
/// (`FieldRegistry.VersionExtractionGroups`).
pub const VERSION_EXTRACTION_GROUPS: ExtractionGroup = ExtractionGroup::FILE_INFO
    .union(ExtractionGroup::TEXT_CONTENT)
    .union(ExtractionGroup::VIDEO_QUALITY)
    .union(ExtractionGroup::AUDIO_QUALITY)
    .union(ExtractionGroup::AUDIO_LANGUAGES);

const fn field(
    name: &'static str,
    display_label: &'static str,
    field_type: FieldType,
    category: FieldCategory,
    allowed_operators: &'static [&'static str],
    extraction_group: ExtractionGroup,
) -> FieldMetadata {
    FieldMetadata {
        name,
        display_label,
        field_type,
        category,
        extraction_group,
        allowed_operators,
        is_user_specific: false,
        is_people_field: false,
    }
}

const fn user_field(
    name: &'static str,
    display_label: &'static str,
    field_type: FieldType,
    allowed_operators: &'static [&'static str],
    extraction_group: ExtractionGroup,
) -> FieldMetadata {
    FieldMetadata {
        is_user_specific: true,
        ..field(
            name,
            display_label,
            field_type,
            FieldCategory::RatingsPlayback,
            allowed_operators,
            extraction_group,
        )
    }
}

const fn people_field(name: &'static str, display_label: &'static str) -> FieldMetadata {
    FieldMetadata {
        is_people_field: true,
        ..field(
            name,
            display_label,
            FieldType::List,
            FieldCategory::PeopleSubFields,
            MULTI_VALUE_OPERATORS,
            ExtractionGroup::PEOPLE,
        )
    }
}

use ExtractionGroup as G;
use FieldCategory as C;
use FieldType as T;

/// Every field, in registration order (`BuildFieldRegistry`; the order
/// `GetAllFieldNames` and the category lists keep).
#[rustfmt::skip]
pub static FIELDS: &[FieldMetadata] = &[
    // Content.
    field("Name", "Name", T::Text, C::Content, STRING_OPERATORS, G::NONE),
    field("SeriesName", "Series Name", T::Text, C::Content, STRING_OPERATORS, G::SERIES_NAME),
    field("SeasonNumber", "Season Number", T::Numeric, C::Content, NUMERIC_OPERATORS, G::NONE),
    field("EpisodeNumber", "Episode Number", T::Numeric, C::Content, NUMERIC_OPERATORS, G::NONE),
    field("SimilarTo", "Similar To", T::Similarity, C::Content, SIMILARITY_OPERATORS, G::SIMILAR_TO),
    field("OfficialRating", "Parental Rating", T::Text, C::Content, STRING_OPERATORS, G::NONE),
    field("CustomRating", "Custom Rating", T::Text, C::Content, STRING_OPERATORS, G::NONE),
    field("Overview", "Overview", T::Text, C::Content, STRING_OPERATORS, G::TEXT_CONTENT),
    field("ProductionYear", "Production Year", T::Numeric, C::Content, NUMERIC_OPERATORS, G::DATES),
    field("ReleaseDate", "Release Date", T::Date, C::Content, DATE_OPERATORS, G::DATES),
    field("LastEpisodeAirDate", "Last Episode Air Date", T::Date, C::Content, DATE_OPERATORS, G::LAST_EPISODE_AIR_DATE),
    field("SeriesStatus", "Series Status", T::Simple, C::Content, SIMPLE_OPERATORS, G::NONE),
    field("ProductionLocations", "Production Locations", T::List, C::Content, MULTI_VALUE_OPERATORS, G::TEXT_CONTENT),
    // Video.
    field("Resolution", "Resolution", T::Resolution, C::Video, NUMERIC_OPERATORS, G::VIDEO_QUALITY),
    field("AspectRatio", "Aspect Ratio", T::AspectRatio, C::Video, ASPECT_RATIO_OPERATORS, G::VIDEO_QUALITY),
    field("Framerate", "Framerate", T::Framerate, C::Video, NUMERIC_OPERATORS, G::VIDEO_QUALITY),
    field("VideoCodec", "Video Codec", T::Text, C::Video, STRING_OPERATORS, G::VIDEO_QUALITY),
    field("VideoProfile", "Video Profile", T::Text, C::Video, STRING_OPERATORS, G::VIDEO_QUALITY),
    field("VideoRange", "Video Range", T::Text, C::Video, STRING_OPERATORS, G::VIDEO_QUALITY),
    field("VideoRangeType", "Video Range Type", T::Text, C::Video, STRING_OPERATORS, G::VIDEO_QUALITY),
    field("Is3D", "Is 3D", T::Boolean, C::Video, BOOLEAN_OPERATORS, G::NONE),
    // Audio.
    field("AudioLanguages", "Audio Languages", T::List, C::Audio, MULTI_VALUE_OPERATORS, G::AUDIO_LANGUAGES),
    field("SubtitleLanguages", "Subtitle Languages", T::List, C::Audio, MULTI_VALUE_OPERATORS, G::AUDIO_LANGUAGES),
    field("AudioBitrate", "Audio Bitrate (kbps)", T::Numeric, C::Audio, NUMERIC_OPERATORS, G::AUDIO_QUALITY),
    field("AudioSampleRate", "Audio Sample Rate (Hz)", T::Numeric, C::Audio, NUMERIC_OPERATORS, G::AUDIO_QUALITY),
    field("AudioBitDepth", "Audio Bit Depth", T::Numeric, C::Audio, NUMERIC_OPERATORS, G::AUDIO_QUALITY),
    field("AudioCodec", "Audio Codec", T::Text, C::Audio, STRING_OPERATORS, G::AUDIO_QUALITY),
    field("AudioProfile", "Audio Profile", T::Text, C::Audio, STRING_OPERATORS, G::AUDIO_QUALITY),
    field("AudioChannels", "Audio Channels", T::Numeric, C::Audio, NUMERIC_OPERATORS, G::AUDIO_QUALITY),
    // Ratings and playback.
    field("CommunityRating", "Community Rating", T::Numeric, C::RatingsPlayback, NUMERIC_OPERATORS, G::NONE),
    field("CriticRating", "Critic Rating", T::Numeric, C::RatingsPlayback, NUMERIC_OPERATORS, G::NONE),
    user_field("Rating", "User Rating", T::Numeric, NUMERIC_OPERATORS, G::USER_DATA),
    user_field("IsFavorite", "Is Favorite", T::Boolean, BOOLEAN_OPERATORS, G::USER_DATA),
    user_field("PlaybackStatus", "Playback Status", T::UserData, SIMPLE_OPERATORS, G::USER_DATA),
    user_field("LastPlayedDate", "Last Played", T::Date, DATE_OPERATORS, G::USER_DATA),
    user_field("NextUnwatched", "Next Unwatched", T::Boolean, BOOLEAN_OPERATORS, G::NEXT_UNWATCHED),
    user_field("PlayCount", "Play Count", T::Numeric, NUMERIC_OPERATORS, G::USER_DATA),
    field("RuntimeMinutes", "Runtime", T::Numeric, C::RatingsPlayback, NUMERIC_OPERATORS, G::TEXT_CONTENT),
    // File.
    field("FileName", "File Name", T::Text, C::File, STRING_OPERATORS, G::FILE_INFO),
    field("FolderPath", "Folder Path", T::Text, C::File, STRING_OPERATORS, G::FILE_INFO),
    field("DateModified", "Date Modified", T::Date, C::File, DATE_OPERATORS, G::FILE_INFO),
    // Library.
    field("LibraryName", "Library Name", T::Text, C::Library, STRING_OPERATORS, G::LIBRARY_INFO),
    field("DateCreated", "Date Added to Library", T::Date, C::Library, DATE_OPERATORS, G::DATES),
    field("DateLastRefreshed", "Last Metadata Refresh", T::Date, C::Library, DATE_OPERATORS, G::DATES),
    field("DateLastSaved", "Last Database Save", T::Date, C::Library, DATE_OPERATORS, G::DATES),
    // Collections and lists.
    field("Collections", "Collection name", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::COLLECTIONS),
    field("Playlists", "Playlist name", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::PLAYLISTS),
    field("Genres", "Genres", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::ITEM_LISTS),
    field("Studios", "Studios", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::ITEM_LISTS),
    field("Tags", "Tags", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::ITEM_LISTS),
    field("Album", "Album", T::Text, C::Collection, STRING_OPERATORS, G::AUDIO_METADATA),
    field("Artists", "Artists", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::AUDIO_METADATA),
    field("AlbumArtists", "Album Artists", T::List, C::Collection, MULTI_VALUE_OPERATORS, G::AUDIO_METADATA),
    field("TrackNumber", "Track Number", T::Numeric, C::Collection, NUMERIC_OPERATORS, G::NONE),
    field("DiscNumber", "Disc Number", T::Numeric, C::Collection, NUMERIC_OPERATORS, G::NONE),
    field("ExternalList", "External List", T::List, C::Collection, SIMPLE_OPERATORS, G::EXTERNAL_LISTS),
    // Provider ids.
    field("ImdbId", "IMDb ID", T::Text, C::Content, STRING_OPERATORS, G::NONE),
    field("TmdbId", "TMDb ID", T::Text, C::Content, STRING_OPERATORS, G::NONE),
    field("TvdbId", "TVDb ID", T::Text, C::Content, STRING_OPERATORS, G::NONE),
    // Fixed values.
    field("ItemType", "Item Type", T::Simple, C::Content, SIMPLE_OPERATORS, G::NONE),
    field("ExtraType", "Extra Type", T::Simple, C::Content, SIMPLE_OPERATORS, G::NONE),
    // People.
    people_field("People", "People (All)"),
    people_field("Actors", "Actors"),
    people_field("ActorRoles", "Actor Roles (Character Names)"),
    people_field("Directors", "Directors"),
    people_field("Composers", "Composers"),
    people_field("Writers", "Writers"),
    people_field("GuestStars", "Guest Stars"),
    people_field("Producers", "Producers"),
    people_field("Conductors", "Conductors"),
    people_field("Lyricists", "Lyricists"),
    people_field("Arrangers", "Arrangers"),
    people_field("SoundEngineers", "Sound Engineers"),
    people_field("Mixers", "Mixers"),
    people_field("Remixers", "Remixers"),
    people_field("Creators", "Creators"),
    people_field("PersonArtists", "Artists (Person Role)"),
    people_field("PersonAlbumArtists", "Album Artists (Person Role)"),
    people_field("Authors", "Authors"),
    people_field("Illustrators", "Illustrators"),
    people_field("Pencilers", "Pencilers"),
    people_field("Inkers", "Inkers"),
    people_field("Colorists", "Colorists"),
    people_field("Letterers", "Letterers"),
    people_field("CoverArtists", "Cover Artists"),
    people_field("Editors", "Editors"),
    people_field("Translators", "Translators"),
];

/// A field by name, without regard to case (`GetField`).
#[must_use]
pub fn get_field(name: &str) -> Option<&'static FieldMetadata> {
    FIELDS
        .iter()
        .find(|f| ferrofin_util::string_extensions::equals_ordinal_ignore_case(f.name, name))
}

/// Every field name, in registration order (`GetAllFieldNames`).
pub fn all_field_names() -> impl Iterator<Item = &'static str> {
    FIELDS.iter().map(|f| f.name)
}

/// A field's extraction group; none for an unknown field
/// (`GetExtractionGroup`).
#[must_use]
pub fn extraction_group(name: &str) -> ExtractionGroup {
    get_field(name).map_or(ExtractionGroup::NONE, |f| f.extraction_group)
}

fn has_type(name: &str, field_type: FieldType) -> bool {
    get_field(name).is_some_and(|f| f.field_type == field_type)
}

/// `IsDateField`.
#[must_use]
pub fn is_date_field(name: &str) -> bool {
    has_type(name, FieldType::Date)
}

/// `IsListField`.
#[must_use]
pub fn is_list_field(name: &str) -> bool {
    has_type(name, FieldType::List)
}

/// `IsNumericField`.
#[must_use]
pub fn is_numeric_field(name: &str) -> bool {
    has_type(name, FieldType::Numeric)
}

/// `IsBooleanField`.
#[must_use]
pub fn is_boolean_field(name: &str) -> bool {
    has_type(name, FieldType::Boolean)
}

/// `IsSimpleField`.
#[must_use]
pub fn is_simple_field(name: &str) -> bool {
    has_type(name, FieldType::Simple)
}

/// `IsResolutionField`.
#[must_use]
pub fn is_resolution_field(name: &str) -> bool {
    has_type(name, FieldType::Resolution)
}

/// `IsAspectRatioField`.
#[must_use]
pub fn is_aspect_ratio_field(name: &str) -> bool {
    has_type(name, FieldType::AspectRatio)
}

/// `IsFramerateField`.
#[must_use]
pub fn is_framerate_field(name: &str) -> bool {
    has_type(name, FieldType::Framerate)
}

/// `IsSimilarityField`.
#[must_use]
pub fn is_similarity_field(name: &str) -> bool {
    has_type(name, FieldType::Similarity)
}

/// `IsPeopleField`.
#[must_use]
pub fn is_people_field(name: &str) -> bool {
    get_field(name).is_some_and(|f| f.is_people_field)
}

/// `IsUserDataField`: whether the field is read per user.
#[must_use]
pub fn is_user_data_field(name: &str) -> bool {
    get_field(name).is_some_and(|f| f.is_user_specific)
}

/// `IsExpensiveField`.
#[must_use]
pub fn is_expensive_field(name: &str) -> bool {
    get_field(name).is_some_and(FieldMetadata::is_expensive)
}

/// The fields of a category, in registration order (`GetFieldsByCategory`).
#[must_use]
pub fn fields_by_category(category: FieldCategory) -> Vec<&'static FieldMetadata> {
    FIELDS.iter().filter(|f| f.category == category).collect()
}

/// The fields carrying every flag of `group`; none for
/// [`ExtractionGroup::NONE`] (`GetFieldsInExtractionGroup`).
#[must_use]
pub fn fields_in_extraction_group(group: ExtractionGroup) -> Vec<&'static str> {
    if group == ExtractionGroup::NONE {
        return Vec::new();
    }
    FIELDS
        .iter()
        .filter(|f| f.extraction_group.contains(group))
        .map(|f| f.name)
        .collect()
}

/// The registry's operators for a field, none for an unknown one
/// (`FieldRegistry.GetOperatorsForField`).
#[must_use]
pub fn registry_operators(name: &str) -> &'static [&'static str] {
    get_field(name).map_or(&[], |f| f.allowed_operators)
}

/// The operators a rule on the field may use: the registry's, or the whole
/// catalogue for a field it does not know (`Operators.GetOperatorsForField`).
#[must_use]
pub fn operators_for_field(name: &str) -> Vec<&'static str> {
    let operators = registry_operators(name);
    if operators.is_empty() {
        ALL_OPERATORS.iter().map(|(value, _)| *value).collect()
    } else {
        operators.to_vec()
    }
}

/// [`operators_for_field`] joined for an error message
/// (`Operators.GetSupportedOperatorsString`).
#[must_use]
pub fn supported_operators_string(name: &str) -> String {
    operators_for_field(name).join(", ")
}

/// The resolutions, value, label and height (`ResolutionTypes.AllResolutions`).
pub const RESOLUTIONS: &[(&str, &str, i32)] = &[
    ("480p", "480p (854x480)", 480),
    ("720p", "720p (1280x720)", 720),
    ("1080p", "1080p (1920x1080)", 1080),
    ("1440p", "1440p (2560x1440)", 1440),
    ("4K", "4K (3840x2160)", 2160),
    ("8K", "8K (7680x4320)", 4320),
];

/// The height of a resolution label, exactly as written; -1 when it is
/// none (`ResolutionTypes.GetHeightForResolution`).
#[must_use]
pub fn height_for_resolution(value: &str) -> i32 {
    RESOLUTIONS
        .iter()
        .find(|(v, _, _)| *v == value)
        .map_or(-1, |(_, _, height)| *height)
}

/// The resolution values (`ResolutionTypes.GetAllValues`).
pub fn resolution_values() -> impl Iterator<Item = &'static str> {
    RESOLUTIONS.iter().map(|(value, _, _)| *value)
}

/// The order options the admin page offers (`GetOrderOptionsForApi`).
const ORDER_OPTIONS: &[(&str, &str)] = &[
    ("NoOrder", "Default"),
    ("Random", "Random"),
    ("Name Ascending", "Name Ascending"),
    ("Name Descending", "Name Descending"),
    ("ProductionYear Ascending", "Production Year Ascending"),
    ("ProductionYear Descending", "Production Year Descending"),
    ("DateCreated Ascending", "Date Created Ascending"),
    ("DateCreated Descending", "Date Created Descending"),
    ("ReleaseDate Ascending", "Release Date Ascending"),
    ("ReleaseDate Descending", "Release Date Descending"),
    ("CommunityRating Ascending", "Community Rating Ascending"),
    ("CommunityRating Descending", "Community Rating Descending"),
    ("Similarity Ascending", "Similarity Ascending"),
    ("Similarity Descending", "Similarity Descending"),
    (
        "PlayCount (owner) Ascending",
        "Play Count (owner) Ascending",
    ),
    (
        "PlayCount (owner) Descending",
        "Play Count (owner) Descending",
    ),
    (
        "PlayCount (all users) Ascending",
        "Play Count (all users) Ascending",
    ),
    (
        "PlayCount (all users) Descending",
        "Play Count (all users) Descending",
    ),
    (
        "LastPlayed (owner) Ascending",
        "Last Played (owner) Ascending",
    ),
    (
        "LastPlayed (owner) Descending",
        "Last Played (owner) Descending",
    ),
    (
        "LastPlayed (all users) Ascending",
        "Last Played (all users) Ascending",
    ),
    (
        "LastPlayed (all users) Descending",
        "Last Played (all users) Descending",
    ),
    (
        "External List Order Ascending",
        "External List Order Ascending",
    ),
    (
        "External List Order Descending",
        "External List Order Descending",
    ),
];

/// The similarity comparison fields, value and label
/// (`GetSimilarityComparisonFieldsForApi`).
const SIMILARITY_COMPARISON_FIELDS: &[(&str, &str)] = &[
    ("Genre", "Genre"),
    ("Tags", "Tags"),
    ("Actors", "Actors"),
    ("ActorRoles", "Actor Roles (Character Names)"),
    ("Writers", "Writers"),
    ("Producers", "Producers"),
    ("Directors", "Directors"),
    ("Studios", "Studios"),
    ("Audio Languages", "Audio Languages"),
    ("Name", "Name"),
    ("Production Year", "Production Year"),
    ("Parental Rating", "Parental Rating"),
];

fn pairs_for_api(pairs: &[(&str, &str)]) -> Vec<Value> {
    pairs
        .iter()
        .map(|(value, label)| json!({ "Value": value, "Label": label }))
        .collect()
}

fn category_for_api(category: FieldCategory) -> Vec<Value> {
    fields_by_category(category)
        .into_iter()
        .map(|f| json!({ "Value": f.name, "Label": f.display_label }))
        .collect()
}

/// The `GET /Plugins/SmartLists/fields` document
/// (`GetAvailableFieldsForApi`), in upstream's member order.
#[must_use]
pub fn available_fields_for_api() -> Value {
    let content: Vec<Value> = category_for_api(FieldCategory::Content)
        .into_iter()
        .filter(|f| f["Value"] != "ItemType")
        .collect();
    let mut version_fields: Vec<&str> = VERSION_FIELDS.to_vec();
    version_fields.sort_unstable();
    let field_operators: serde_json::Map<String, Value> = FIELDS
        .iter()
        .map(|f| (f.name.to_owned(), json!(f.allowed_operators)))
        .collect();
    json!({
        "ContentFields": content,
        "VideoFields": category_for_api(FieldCategory::Video),
        "AudioFields": category_for_api(FieldCategory::Audio),
        "RatingsPlaybackFields": category_for_api(FieldCategory::RatingsPlayback),
        "FileFields": category_for_api(FieldCategory::File),
        "LibraryFields": category_for_api(FieldCategory::Library),
        "PeopleFields": [{ "Value": "People", "Label": "People" }],
        "PeopleSubFields": category_for_api(FieldCategory::PeopleSubFields),
        "CollectionFields": category_for_api(FieldCategory::Collection),
        "SimilarityComparisonFields": pairs_for_api(SIMILARITY_COMPARISON_FIELDS),
        "VersionFields": version_fields,
        "Operators": pairs_for_api(ALL_OPERATORS),
        "FieldOperators": field_operators,
        "OrderOptions": pairs_for_api(ORDER_OPTIONS),
    })
}

/// What a list's rules and orders need extracted (upstream
/// `FieldRequirements`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRequirements {
    /// The groups to fill.
    pub required_groups: ExtractionGroup,
    /// Whether every `NextUnwatched` rule also counts series not started.
    pub include_unwatched_series: bool,
    /// The other users rules name, `N`-formatted, each once.
    pub additional_user_ids: Vec<String>,
    /// The `SimilarTo` rules.
    pub similar_to_expressions: Vec<Expression>,
    /// How deep collection membership follows nested collections.
    pub collection_recursion_depth: i32,
    /// Every external list a rule names.
    pub external_list_urls: Vec<String>,
    /// The external lists an `Equal` rule names.
    pub included_external_list_urls: Vec<String>,
}

impl Default for FieldRequirements {
    fn default() -> Self {
        Self {
            required_groups: ExtractionGroup::NONE,
            include_unwatched_series: true,
            additional_user_ids: Vec::new(),
            similar_to_expressions: Vec::new(),
            collection_recursion_depth: 1,
            external_list_urls: Vec::new(),
            included_external_list_urls: Vec::new(),
        }
    }
}

/// The group a random group selection's field needs
/// (`RandomGroupSelectionDto.GetExtractionGroup`).
#[must_use]
pub fn random_group_extraction_group(group_by: Option<&str>) -> ExtractionGroup {
    match group_by {
        Some("Artists" | "AlbumArtists" | "Album") => ExtractionGroup::AUDIO_METADATA,
        Some("SeriesName") => ExtractionGroup::SERIES_NAME,
        Some("Genres" | "Studios" | "Tags") => ExtractionGroup::ITEM_LISTS,
        _ => ExtractionGroup::NONE,
    }
}

impl FieldRequirements {
    /// What `expression_sets` and the orders named `order_names` need
    /// (`FieldRequirements.Analyze`).
    #[must_use]
    pub fn analyze(
        expression_sets: &[ExpressionSet],
        order_names: Option<&[&str]>,
        random_group_selection: Option<&RandomGroupSelectionDto>,
    ) -> Self {
        let mut requirements = Self::default();
        if let Some(selection) = random_group_selection
            && selection.enabled
            && selection
                .group_by
                .as_deref()
                .is_some_and(|g| !g.trim().is_empty())
        {
            requirements.required_groups |=
                random_group_extraction_group(selection.group_by.as_deref());
        }
        let all: Vec<&Expression> = expression_sets
            .iter()
            .flat_map(|set| set.expressions.iter().flatten())
            .collect();
        for expression in &all {
            let member = expression.member();
            requirements.required_groups |= extraction_group(member);
            let mut parent = |target: &str, include: bool, group: ExtractionGroup| {
                if member == target && include {
                    requirements.required_groups |= group;
                }
            };
            parent(
                "Tags",
                expression.include_parent_tags_effective(),
                ExtractionGroup::PARENT_TAGS,
            );
            parent(
                "Studios",
                expression.include_parent_studios_effective(),
                ExtractionGroup::PARENT_STUDIOS,
            );
            parent(
                "Genres",
                expression.include_parent_genres_effective()
                    || expression.only_album_genres == Some(true),
                ExtractionGroup::PARENT_GENRES,
            );
            parent(
                "IsFavorite",
                expression.include_parent_favorite == Some(true),
                ExtractionGroup::PARENT_FAVORITE,
            );
            if member == "SimilarTo" {
                requirements
                    .similar_to_expressions
                    .push((*expression).clone());
            }
            if member == "ExternalList"
                && let Some(url) = expression
                    .target_value
                    .as_deref()
                    .filter(|v| !v.trim().is_empty())
            {
                requirements.external_list_urls.push(url.to_owned());
                if expression.operator.as_deref() == Some("Equal") {
                    requirements
                        .included_external_list_urls
                        .push(url.to_owned());
                }
            }
            if let Some(user) = expression
                .user_id
                .as_deref()
                .filter(|u| !u.is_empty())
                .and_then(ferrofin_util::guid_extensions::parse_dotnet_guid)
            {
                requirements
                    .additional_user_ids
                    .push(user.simple().to_string());
            }
        }
        let mut seen = HashSet::new();
        requirements
            .additional_user_ids
            .retain(|id| seen.insert(id.clone()));
        if let Some(orders) = order_names {
            requirements.required_groups |= order_groups(orders);
        }
        requirements.include_unwatched_series = all
            .iter()
            .filter(|e| e.member() == "NextUnwatched")
            .all(|e| e.include_unwatched_series != Some(false));
        requirements.collection_recursion_depth = 1;
        requirements
    }
}

/// The groups the orders named `orders` sort by: a name holding
/// `SeriesName`, `Runtime`, `Artist` or `Album`, or `LastEpisodeAirDate`, any
/// case.
fn order_groups(orders: &[&str]) -> ExtractionGroup {
    let any = |needle: &str| {
        let needle = ferrofin_util::string_extensions::ordinal_ignore_case_key(needle);
        orders.iter().any(|name| {
            ferrofin_util::string_extensions::ordinal_ignore_case_key(name).contains(&needle)
        })
    };
    let mut groups = ExtractionGroup::NONE;
    if any("SeriesName") {
        groups |= ExtractionGroup::SERIES_NAME;
    }
    if any("Runtime") {
        groups |= ExtractionGroup::TEXT_CONTENT;
    }
    if any("Artist") || any("Album") {
        groups |= ExtractionGroup::AUDIO_METADATA;
    }
    if any("LastEpisodeAirDate") {
        groups |= ExtractionGroup::LAST_EPISODE_AIR_DATE;
    }
    groups
}

#[cfg(test)]
mod tests;
