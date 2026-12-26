// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The rule compiler (`Core/QueryEngine/Engine.cs`).
//!
//! Upstream builds a LINQ expression tree per rule and compiles it to a
//! `Func<Operand, bool>`; here a rule compiles to a closure over the
//! [`Operand`]. Upstream's `Expression.PropertyOrField(param, MemberName)`,
//! which finds an operand property by name without regard to case, is the
//! [`MEMBERS`] table, and the CLR type it dispatches on is the [`Member`]
//! variant. An `ArgumentException` out of `CompileRule` is
//! [`EngineError::Invalid`]; an exception out of the compiled delegate (a
//! regex timeout, a null argument, a date out of range) is
//! [`EngineError::Evaluation`], and fails the refresh as it does upstream.
//!
//! Regexes are .NET patterns read through the intro skipper's translation
//! ([`dotnet_pattern`]) and matched by fancy-regex, case-sensitively
//! (`RegexOptions.None`). Upstream bounds a match with a 1 s timeout;
//! fancy-regex bounds its backtracking instead, and a match that exhausts the
//! budget is upstream's timeout error.
// Upstream compares its sentinels (a never-played -1, an unknown date's 0)
// and its numbers exactly.
#![allow(clippy::float_cmp)]

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{DateTime, Datelike, Months, NaiveDate, TimeDelta, Utc};
use fancy_regex::Regex;
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::invariant_float;
use ferrofin_util::string_extensions::{equals_ordinal_ignore_case, ordinal_ignore_case_key};

use super::aspect_ratio;
use super::fields;
use super::model::{Expression, is_container_type};
use super::name_formatter::NameAffixes;
use super::operand::{Operand, PLAYED, UNPLAYED};
use crate::intro_skipper::dotnet_pattern;

/// Why a rule failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// The rule does not compile: an unknown field, an operator the field
    /// does not take, a value that does not parse.
    #[error("{0}")]
    Invalid(String),
    /// Evaluating the rule failed: a regex that backtracks past its budget,
    /// a null argument, a date out of range.
    #[error("{0}")]
    Evaluation(String),
}

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::Invalid(message.into())
}

type Eval = Box<dyn Fn(&Operand) -> Result<bool, EngineError> + Send + Sync>;

/// A compiled rule (upstream's `Func<Operand, bool>`).
pub struct CompiledRule {
    eval: Eval,
}

impl CompiledRule {
    /// Whether `operand` matches the rule; an error where evaluating it
    /// throws upstream.
    ///
    /// # Errors
    ///
    /// [`EngineError::Evaluation`] when evaluating fails.
    pub fn matches(&self, operand: &Operand) -> Result<bool, EngineError> {
        (self.eval)(operand)
    }
}

impl fmt::Debug for CompiledRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CompiledRule")
    }
}

/// Compiles `rule` (`Engine.CompileRule`). `default_user_id` is the list's
/// user, read by a user-specific field whose rule names none; `affixes` are
/// the configured name prefix and suffix, stripped from container names.
///
/// # Errors
///
/// [`EngineError::Invalid`] when the rule does not compile.
pub fn compile_rule(
    rule: &Expression,
    default_user_id: &str,
    affixes: &Arc<NameAffixes>,
) -> Result<CompiledRule, EngineError> {
    Ok(CompiledRule {
        eval: build_expr(rule, default_user_id, affixes)?,
    })
}

fn pure(f: impl Fn(&Operand) -> bool + Send + Sync + 'static) -> Eval {
    Box::new(move |o| Ok(f(o)))
}

fn constant(value: bool) -> Eval {
    Box::new(move |_| Ok(value))
}

fn and_also(left: Eval, right: Eval) -> Eval {
    Box::new(move |o| Ok(left(o)? && right(o)?))
}

fn or_else(left: Eval, right: Eval) -> Eval {
    Box::new(move |o| Ok(left(o)? || right(o)?))
}

fn not(inner: Eval) -> Eval {
    Box::new(move |o| Ok(!inner(o)?))
}

/// An operand member as upstream's reflection sees it: its CLR type and how
/// to read it.
#[derive(Clone, Copy)]
pub enum Member {
    /// `string`.
    Text(fn(&Operand) -> &str),
    /// `List<string>` or `IReadOnlyList<string>`.
    List(fn(&Operand) -> &[String]),
    /// `bool`.
    Bool(fn(&Operand) -> bool),
    /// `int`.
    Int(fn(&Operand) -> i32),
    /// `float`.
    Float(fn(&Operand) -> f32),
    /// `double`.
    Double(fn(&Operand) -> f64),
    /// `int?`.
    NullableInt(fn(&Operand) -> Option<i32>),
    /// `float?`.
    NullableFloat(fn(&Operand) -> Option<f32>),
    /// One of the per-user dictionaries (`PlaybackStatusByUser`, …): an
    /// enumerable of key-value pairs to the engine, which no operator takes.
    Dictionary,
}

impl Member {
    /// The CLR type's name, as upstream's messages print it.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Text(_) => "String",
            Self::List(_) => "List`1",
            Self::Bool(_) => "Boolean",
            Self::Int(_) => "Int32",
            Self::Float(_) => "Single",
            Self::Double(_) => "Double",
            Self::NullableInt(_) | Self::NullableFloat(_) => "Nullable`1",
            Self::Dictionary => "Dictionary`2",
        }
    }
}

/// The operand's public properties in upstream's declaration order
/// (`Operand.cs`), by name.
#[rustfmt::skip]
pub static MEMBERS: &[(&str, Member)] = &[
    ("CommunityRating", Member::Float(|o| o.community_rating)),
    ("CriticRating", Member::Float(|o| o.critic_rating)),
    ("Genres", Member::List(|o| &o.genres[..])),
    ("Name", Member::Text(|o| o.name.as_str())),
    ("FolderPath", Member::Text(|o| o.folder_path.as_str())),
    ("FileName", Member::Text(|o| o.file_name.as_str())),
    ("ProductionYear", Member::Int(|o| o.production_year)),
    ("SeasonNumber", Member::NullableInt(|o| o.season_number)),
    ("EpisodeNumber", Member::NullableInt(|o| o.episode_number)),
    ("TrackNumber", Member::NullableInt(|o| o.track_number)),
    ("DiscNumber", Member::NullableInt(|o| o.disc_number)),
    ("Studios", Member::List(|o| &o.studios[..])),
    ("MediaType", Member::Text(|o| o.media_type.as_str())),
    ("ItemType", Member::Text(|o| o.item_type.as_str())),
    ("ExtraType", Member::Text(|o| o.extra_type.as_str())),
    ("Album", Member::Text(|o| o.album.as_str())),
    ("Overview", Member::Text(|o| o.overview.as_str())),
    ("DateCreated", Member::Double(|o| o.date_created)),
    ("DateLastRefreshed", Member::Double(|o| o.date_last_refreshed)),
    ("DateLastSaved", Member::Double(|o| o.date_last_saved)),
    ("DateModified", Member::Double(|o| o.date_modified)),
    ("ReleaseDate", Member::Double(|o| o.release_date)),
    ("Tags", Member::List(|o| &o.tags[..])),
    ("ParentTags", Member::List(|o| &o.parent_tags[..])),
    ("ParentStudios", Member::List(|o| &o.parent_studios[..])),
    ("ParentGenres", Member::List(|o| &o.parent_genres[..])),
    ("ParentAlbumGenres", Member::List(|o| &o.parent_album_genres[..])),
    ("RuntimeMinutes", Member::Double(|o| o.runtime_minutes)),
    ("OfficialRating", Member::Text(|o| o.official_rating.as_str())),
    ("AudioLanguages", Member::List(|o| &o.audio_languages[..])),
    ("DefaultAudioLanguages", Member::List(|o| &o.default_audio_languages[..])),
    ("People", Member::List(|o| &o.people.all_people[..])),
    ("Actors", Member::List(|o| &o.people.actors[..])),
    ("ActorRoles", Member::List(|o| &o.people.actor_roles[..])),
    ("Directors", Member::List(|o| &o.people.directors[..])),
    ("Composers", Member::List(|o| &o.people.composers[..])),
    ("Writers", Member::List(|o| &o.people.writers[..])),
    ("GuestStars", Member::List(|o| &o.people.guest_stars[..])),
    ("Producers", Member::List(|o| &o.people.producers[..])),
    ("Conductors", Member::List(|o| &o.people.conductors[..])),
    ("Lyricists", Member::List(|o| &o.people.lyricists[..])),
    ("Arrangers", Member::List(|o| &o.people.arrangers[..])),
    ("SoundEngineers", Member::List(|o| &o.people.sound_engineers[..])),
    ("Mixers", Member::List(|o| &o.people.mixers[..])),
    ("Remixers", Member::List(|o| &o.people.remixers[..])),
    ("Creators", Member::List(|o| &o.people.creators[..])),
    ("PersonArtists", Member::List(|o| &o.people.person_artists[..])),
    ("PersonAlbumArtists", Member::List(|o| &o.people.person_album_artists[..])),
    ("Authors", Member::List(|o| &o.people.authors[..])),
    ("Illustrators", Member::List(|o| &o.people.illustrators[..])),
    ("Pencilers", Member::List(|o| &o.people.pencilers[..])),
    ("Inkers", Member::List(|o| &o.people.inkers[..])),
    ("Colorists", Member::List(|o| &o.people.colorists[..])),
    ("Letterers", Member::List(|o| &o.people.letterers[..])),
    ("CoverArtists", Member::List(|o| &o.people.cover_artists[..])),
    ("Editors", Member::List(|o| &o.people.editors[..])),
    ("Translators", Member::List(|o| &o.people.translators[..])),
    ("ImdbId", Member::Text(|o| o.imdb_id.as_str())),
    ("TmdbId", Member::Text(|o| o.tmdb_id.as_str())),
    ("TvdbId", Member::Text(|o| o.tvdb_id.as_str())),
    ("Artists", Member::List(|o| &o.artists[..])),
    ("AlbumArtists", Member::List(|o| &o.album_artists[..])),
    ("AudioBitrate", Member::Int(|o| o.audio_bitrate)),
    ("AudioSampleRate", Member::Int(|o| o.audio_sample_rate)),
    ("AudioBitDepth", Member::Int(|o| o.audio_bit_depth)),
    ("AudioCodec", Member::Text(|o| o.audio_codec.as_str())),
    ("AudioProfile", Member::Text(|o| o.audio_profile.as_str())),
    ("AudioChannels", Member::Int(|o| o.audio_channels)),
    ("Resolution", Member::Text(|o| o.resolution.as_str())),
    ("AspectRatio", Member::Text(|o| o.aspect_ratio.as_str())),
    ("Framerate", Member::NullableFloat(|o| o.framerate)),
    ("VideoCodec", Member::Text(|o| o.video_codec.as_str())),
    ("VideoProfile", Member::Text(|o| o.video_profile.as_str())),
    ("VideoRange", Member::Text(|o| o.video_range.as_str())),
    ("VideoRangeType", Member::Text(|o| o.video_range_type.as_str())),
    ("Is3D", Member::Bool(|o| o.is_3d)),
    ("Collections", Member::List(|o| &o.collections[..])),
    ("Playlists", Member::List(|o| &o.playlists[..])),
    ("ExternalList", Member::List(|o| &o.external_list[..])),
    ("SeriesName", Member::Text(|o| o.series_name.as_str())),
    ("SeriesStatus", Member::Text(|o| o.series_status.as_str())),
    ("ProductionLocations", Member::List(|o| &o.production_locations[..])),
    ("LibraryName", Member::Text(|o| o.library_name.as_str())),
    ("LibraryNames", Member::List(|o| &o.library_names[..])),
    ("CustomRating", Member::Text(|o| o.custom_rating.as_str())),
    ("SubtitleLanguages", Member::List(|o| &o.subtitle_languages[..])),
    ("LastEpisodeAirDate", Member::Double(|o| o.last_episode_air_date)),
    ("PlaybackStatusByUser", Member::Dictionary),
    ("PlayCountByUser", Member::Dictionary),
    ("RatingByUser", Member::Dictionary),
    ("IsFavoriteByUser", Member::Dictionary),
    ("ParentIsFavoriteByUser", Member::Dictionary),
    ("NextUnwatchedByUser", Member::Dictionary),
    ("LastPlayedDateByUser", Member::Dictionary),
    ("SimilarityScore", Member::NullableFloat(|o| o.similarity_score)),
];

/// The operand member `name`, without regard to case
/// (`Expression.PropertyOrField`).
#[must_use]
pub fn member(name: &str) -> Option<Member> {
    MEMBERS
        .iter()
        .find(|(member, _)| equals_ordinal_ignore_case(member, name))
        .map(|(_, member)| *member)
}

fn property_or_field(name: &str) -> Result<Member, EngineError> {
    member(name).ok_or_else(|| {
        invalid(format!(
            "'{name}' is not a member of type 'Jellyfin.Plugin.SmartLists.Core.QueryEngine.Operand'"
        ))
    })
}

/// What a per-user accessor returns (`Get{Field}ByUser`).
#[derive(Clone, Copy)]
pub enum UserMember {
    /// `string`.
    Text(for<'a> fn(&'a Operand, &str) -> &'a str),
    /// `int`.
    Int(fn(&Operand, &str) -> i32),
    /// `double`.
    Double(fn(&Operand, &str) -> f64),
    /// `bool`.
    Bool(fn(&Operand, &str) -> bool),
}

/// The per-user accessor of `field` (`Operand.Get{Field}ByUser`), exactly
/// as named.
#[must_use]
pub fn user_member(field: &str) -> Option<UserMember> {
    Some(match field {
        "PlaybackStatus" => UserMember::Text(Operand::playback_status_by_user),
        "PlayCount" => UserMember::Int(Operand::play_count_by_user),
        "Rating" => UserMember::Double(Operand::rating_by_user),
        "IsFavorite" => UserMember::Bool(Operand::is_favorite_by_user),
        "ParentIsFavorite" => UserMember::Bool(Operand::parent_is_favorite_by_user),
        "NextUnwatched" => UserMember::Bool(Operand::next_unwatched_by_user),
        "LastPlayedDate" => UserMember::Double(Operand::last_played_date_by_user),
        _ => return None,
    })
}

/// The user id in the `N` form the per-user dictionaries key by, when it is
/// a GUID (`NormalizeUserId`).
fn normalize_user_id(user_id: &str) -> String {
    parse_dotnet_guid(user_id).map_or_else(|| user_id.to_owned(), |g| g.simple().to_string())
}

/// A comparison `MakeBinary` builds from an `ExpressionType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Equal,
    NotEqual,
    GreaterThan,
    GreaterThanOrEqual,
    LessThan,
    LessThanOrEqual,
}

impl Cmp {
    fn apply<T: PartialOrd + Copy>(self, left: T, right: T) -> bool {
        match self {
            Self::Equal => left == right,
            Self::NotEqual => left != right,
            Self::GreaterThan => left > right,
            Self::GreaterThanOrEqual => left >= right,
            Self::LessThan => left < right,
            Self::LessThanOrEqual => left <= right,
        }
    }

    /// The registry's operator names for the six comparisons.
    fn from_operator(operator: &str) -> Option<Self> {
        Some(match operator {
            "Equal" => Self::Equal,
            "NotEqual" => Self::NotEqual,
            "GreaterThan" => Self::GreaterThan,
            "GreaterThanOrEqual" => Self::GreaterThanOrEqual,
            "LessThan" => Self::LessThan,
            "LessThanOrEqual" => Self::LessThanOrEqual,
            _ => return None,
        })
    }
}

/// `System.Linq.Expressions.ExpressionType`, by value.
const EXPRESSION_TYPES: [&str; 84] = [
    "Add",
    "AddChecked",
    "And",
    "AndAlso",
    "ArrayLength",
    "ArrayIndex",
    "Call",
    "Coalesce",
    "Conditional",
    "Constant",
    "Convert",
    "ConvertChecked",
    "Divide",
    "Equal",
    "ExclusiveOr",
    "GreaterThan",
    "GreaterThanOrEqual",
    "Invoke",
    "Lambda",
    "LeftShift",
    "LessThan",
    "LessThanOrEqual",
    "ListInit",
    "MemberAccess",
    "MemberInit",
    "Modulo",
    "Multiply",
    "MultiplyChecked",
    "Negate",
    "UnaryPlus",
    "New",
    "NewArrayInit",
    "NewArrayBounds",
    "Not",
    "NotEqual",
    "Or",
    "OrElse",
    "Parameter",
    "Power",
    "Quote",
    "RightShift",
    "Subtract",
    "SubtractChecked",
    "TypeAs",
    "TypeIs",
    "Assign",
    "Block",
    "DebugInfo",
    "Decrement",
    "Dynamic",
    "Default",
    "Extension",
    "Goto",
    "Increment",
    "Index",
    "Label",
    "RuntimeVariables",
    "Loop",
    "Switch",
    "Throw",
    "Try",
    "Unbox",
    "AddAssign",
    "AndAssign",
    "DivideAssign",
    "ExclusiveOrAssign",
    "LeftShiftAssign",
    "ModuloAssign",
    "MultiplyAssign",
    "OrAssign",
    "PowerAssign",
    "RightShiftAssign",
    "SubtractAssign",
    "AddAssignChecked",
    "MultiplyAssignChecked",
    "SubtractAssignChecked",
    "PreIncrementAssign",
    "PreDecrementAssign",
    "PostIncrementAssign",
    "PostDecrementAssign",
    "TypeEqual",
    "OnesComplement",
    "IsTrue",
    "IsFalse",
];

/// What `Enum.TryParse(op, out ExpressionType binary)` and then
/// `MakeBinary(binary, left, right)` give for a comparison of two numbers.
enum Binary {
    /// One of the six comparisons.
    Comparison(Cmp),
    /// A value that parses but builds no comparison: `MakeBinary` throws, or
    /// the lambda's body is not a `bool`.
    NotAComparison(String),
    /// Not an `ExpressionType`.
    Unknown,
}

/// `Enum.TryParse<ExpressionType>(op)`: case-sensitive names, white space
/// around each, a comma-separated list ORed together, or a number.
fn binary_operator(operator: Option<&str>) -> Binary {
    let Some(text) = operator else {
        return Binary::Unknown;
    };
    let trimmed = text.trim();
    let value = if trimmed.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+') {
        match parse_int(trimmed) {
            Some(value) => value,
            None => return Binary::Unknown,
        }
    } else {
        let mut value = 0;
        for name in trimmed.split(',') {
            let name = name.trim();
            match EXPRESSION_TYPES.iter().position(|n| *n == name) {
                Some(index) => value |= i32::try_from(index).unwrap_or(i32::MAX),
                None => return Binary::Unknown,
            }
        }
        value
    };
    let name = usize::try_from(value)
        .ok()
        .and_then(|v| EXPRESSION_TYPES.get(v))
        .copied();
    match name.and_then(Cmp::from_operator) {
        Some(cmp) => Binary::Comparison(cmp),
        None => Binary::NotAComparison(name.map_or_else(|| value.to_string(), str::to_owned)),
    }
}

/// The comparison `operator` names for a numeric field, or the message
/// upstream's `unsupported` arm throws.
fn comparison(
    operator: Option<&str>,
    unsupported: impl FnOnce() -> String,
) -> Result<Cmp, EngineError> {
    match binary_operator(operator) {
        Binary::Comparison(cmp) => Ok(cmp),
        Binary::NotAComparison(name) => Err(invalid(format!(
            "The binary operator {name} does not build a comparison for '{}'.",
            operator.unwrap_or_default()
        ))),
        Binary::Unknown => Err(invalid(unsupported())),
    }
}

/// `int.TryParse(text)` in the invariant culture (`NumberStyles.Integer`):
/// ASCII white space around, one sign, ASCII digits, in range.
#[must_use]
pub fn parse_int(text: &str) -> Option<i32> {
    let text = text
        .trim_end_matches('\0')
        .trim_matches(|c: char| matches!(c, ' ' | '\t'..='\r'));
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let magnitude: i64 = digits.bytes().try_fold(0_i64, |acc, b| {
        acc.checked_mul(10)?.checked_add(i64::from(b - b'0'))
    })?;
    i32::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// `T.TryParse(text, NumberStyles.Float, CultureInfo.InvariantCulture)`:
/// the invariant float parse without group separators.
fn parse_float_style<T: std::str::FromStr>(text: &str) -> Option<T> {
    if text.contains(',') {
        return None;
    }
    invariant_float::parse(text)
}

/// `bool.TryParse`: `true` or `false` in any case, white space and NULs
/// around.
fn parse_bool(text: &str) -> Option<bool> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if text.eq_ignore_ascii_case("true") {
        Some(true)
    } else if text.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// `ValidateAndParseBooleanValue`: a non-blank value, quotes stripped, that
/// `bool.TryParse` reads.
///
/// # Errors
///
/// [`EngineError::Invalid`] when the value is blank or not a boolean.
pub fn validate_and_parse_boolean_value(
    target: Option<&str>,
    field: &str,
) -> Result<bool, EngineError> {
    let raw = target.unwrap_or_default();
    if raw.trim().is_empty() {
        return Err(invalid(format!(
            "Boolean comparison requires a valid true/false value for field '{field}', but got: '{raw}'"
        )));
    }
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'');
    parse_bool(cleaned).ok_or_else(|| {
        invalid(format!(
            "Invalid boolean value '{raw}' for field '{field}'. Expected 'true' or 'false'."
        ))
    })
}

/// `DateTime.TryParseExact(text, "yyyy-MM-dd", InvariantCulture,
/// DateTimeStyles.None)`: four, two and two ASCII digits, a real date.
#[must_use]
pub fn parse_date(text: &str) -> Option<NaiveDate> {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let part = bytes.get(range)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| part.iter().fold(0, |acc, b| acc * 10 + u32::from(b - b'0')))
    };
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = i32::try_from(digits(0..4)?).ok()?;
    if year < 1 {
        return None;
    }
    NaiveDate::from_ymd_opt(year, digits(5..7)?, digits(8..10)?)
}

fn midnight_seconds(date: NaiveDate) -> f64 {
    #[allow(clippy::cast_precision_loss)] // ±2.5e11 is exact in a double
    let seconds = date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp() as f64;
    seconds
}

/// `ConvertDateStringToUnixTimestamp`: the UTC midnight of a `yyyy-MM-dd`
/// date, in Unix seconds.
fn date_timestamp(target: &str) -> Option<f64> {
    if target.trim().is_empty() {
        return None;
    }
    parse_date(target).map(midnight_seconds)
}

fn invalid_date(r: &Expression) -> EngineError {
    invalid(format!(
        "Invalid date format '{}' for field '{}'. Expected format: YYYY-MM-DD",
        r.target_value.as_deref().unwrap_or_default(),
        r.member()
    ))
}

/// The UTC day `[start, end)` of the rule's date (`BuildDateEqualityExpression`).
fn day_range(r: &Expression) -> Result<(f64, f64), EngineError> {
    let date = r
        .target_value
        .as_deref()
        .and_then(parse_date)
        .ok_or_else(|| invalid_date(r))?;
    let next = date
        .succ_opt()
        .filter(|d| d.year() <= 9999)
        .ok_or_else(|| {
            invalid("The added or subtracted value results in an un-representable DateTime.")
        })?;
    Ok((midnight_seconds(date), midnight_seconds(next)))
}

/// The smallest and largest Unix seconds `DateTimeOffset.FromUnixTimeSeconds`
/// takes.
const MIN_UNIX_SECONDS: i64 = -62_135_596_800;
const MAX_UNIX_SECONDS: i64 = 253_402_300_799;

/// `DateTimeOffset.FromUnixTimeSeconds((long)timestamp).UtcDateTime.DayOfWeek`,
/// 0 for Sunday.
fn weekday_of(timestamp: f64) -> Result<u32, EngineError> {
    #[allow(clippy::cast_possible_truncation)] // `(long)` truncates
    let seconds = timestamp as i64;
    if timestamp.is_nan() || !(MIN_UNIX_SECONDS..=MAX_UNIX_SECONDS).contains(&seconds) {
        return Err(EngineError::Evaluation(format!(
            "Valid values are between {MIN_UNIX_SECONDS} and {MAX_UNIX_SECONDS}, inclusive. (Parameter 'seconds')"
        )));
    }
    DateTime::from_timestamp(seconds, 0)
        .map(|d| d.weekday().num_days_from_sunday())
        .ok_or_else(|| EngineError::Evaluation(format!("{seconds} is out of range")))
}

/// The target day of a `Weekday` rule, 0 (Sunday) to 6.
fn weekday_target(r: &Expression) -> Result<u32, EngineError> {
    let raw = r.target_value.as_deref().unwrap_or_default();
    if raw.trim().is_empty() {
        return Err(invalid(format!(
            "Weekday comparison requires a valid day of week value (0-6) for field '{}', but got: '{raw}'",
            r.member()
        )));
    }
    parse_int(raw)
        .and_then(|d| u32::try_from(d).ok())
        .filter(|d| *d <= 6)
        .ok_or_else(|| {
            invalid(format!(
                "Invalid day of week value '{raw}' for field '{}'. Expected integer 0-6 (0=Sunday, 6=Saturday).",
                r.member()
            ))
        })
}

fn weekday_expr(
    r: &Expression,
    read: impl Fn(&Operand) -> f64 + Send + Sync + 'static,
) -> Result<Eval, EngineError> {
    let target = weekday_target(r)?;
    Ok(Box::new(move |o| Ok(weekday_of(read(o))? == target)))
}

/// A relative date's unit and count (`BuildRelativeDateCutoffExpression`).
#[derive(Debug, Clone, Copy)]
enum RelativeUnit {
    Hours,
    Days,
    Weeks,
    Months,
    Years,
}

/// `num:unit`, a non-negative count and a unit in any case.
fn relative_date(r: &Expression) -> Result<(i32, RelativeUnit), EngineError> {
    let raw = r.target_value.as_deref().unwrap_or_default();
    let operator = r.operator.as_deref().unwrap_or_default();
    let mut parts = raw.split(':');
    let (Some(count), Some(unit), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(invalid(format!(
            "'{operator}' requires value in format number:unit, but got: '{raw}'"
        )));
    };
    let Some(count) = parse_int(count).filter(|n| *n >= 0) else {
        return Err(invalid(format!(
            "'{operator}' requires value in format number:unit, but got: '{raw}'"
        )));
    };
    let unit = ferrofin_util::string_extensions::lower_invariant(unit);
    let unit = match unit.as_str() {
        "hours" => RelativeUnit::Hours,
        "days" => RelativeUnit::Days,
        "weeks" => RelativeUnit::Weeks,
        "months" => RelativeUnit::Months,
        "years" => RelativeUnit::Years,
        _ => return Err(invalid(format!("Unknown unit '{unit}' for '{operator}'"))),
    };
    Ok((count, unit))
}

fn out_of_range() -> EngineError {
    EngineError::Evaluation(
        "The added or subtracted value results in an un-representable DateTime.".to_owned(),
    )
}

/// `DateTimeOffset.UtcNow.Add…(-num).ToUnixTimeSeconds()`, computed when the
/// rule is evaluated, so a cached rule never goes stale.
fn relative_cutoff(now: DateTime<Utc>, count: i32, unit: RelativeUnit) -> Result<f64, EngineError> {
    let shifted = match unit {
        RelativeUnit::Hours => {
            now.checked_sub_signed(TimeDelta::try_hours(i64::from(count)).ok_or_else(out_of_range)?)
        }
        RelativeUnit::Days => {
            now.checked_sub_signed(TimeDelta::try_days(i64::from(count)).ok_or_else(out_of_range)?)
        }
        // `-num * 7` in unchecked `int` arithmetic, as upstream computes it.
        RelativeUnit::Weeks => {
            let days = count.wrapping_neg().wrapping_mul(7);
            now.checked_add_signed(TimeDelta::try_days(i64::from(days)).ok_or_else(out_of_range)?)
        }
        RelativeUnit::Months => {
            if count > 120_000 {
                return Err(out_of_range());
            }
            now.checked_sub_months(Months::new(count.unsigned_abs()))
        }
        RelativeUnit::Years => {
            if count > 10_000 {
                return Err(out_of_range());
            }
            now.checked_sub_months(Months::new(count.unsigned_abs() * 12))
        }
    };
    let shifted = shifted
        .filter(|d| (1..=9999).contains(&d.year()))
        .ok_or_else(out_of_range)?;
    #[allow(clippy::cast_precision_loss)] // ±2.5e11 is exact in a double
    let seconds = shifted.timestamp() as f64;
    Ok(seconds)
}

/// `NewerThan` (`>=` the cutoff) or `OlderThan` (`<` it).
fn relative_expr(
    r: &Expression,
    read: impl Fn(&Operand) -> f64 + Send + Sync + 'static,
) -> Result<Eval, EngineError> {
    let (count, unit) = relative_date(r)?;
    let newer = r.operator.as_deref() == Some("NewerThan");
    Ok(Box::new(move |o| {
        let cutoff = relative_cutoff(Utc::now(), count, unit)?;
        let value = read(o);
        Ok(if newer {
            value >= cutoff
        } else {
            value < cutoff
        })
    }))
}

fn date_equality(
    r: &Expression,
    read: impl Fn(&Operand) -> f64 + Send + Sync + 'static,
) -> Result<Eval, EngineError> {
    let (start, end) = day_range(r)?;
    Ok(pure(move |o| {
        let value = read(o);
        value >= start && value < end
    }))
}

fn date_inequality(
    r: &Expression,
    read: impl Fn(&Operand) -> f64 + Send + Sync + 'static,
) -> Result<Eval, EngineError> {
    let (start, end) = day_range(r)?;
    Ok(pure(move |o| {
        let value = read(o);
        value < start || value >= end
    }))
}

/// The regexes compiled so far, by pattern (`_regexCache`).
static REGEX_CACHE: LazyLock<Mutex<HashMap<String, Regex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The pattern compiled, case-sensitively, from the cache
/// (`GetOrCreateRegex`); upstream's message when it is not a valid pattern.
fn get_or_create_regex(pattern: Option<&str>) -> Result<Regex, EngineError> {
    let Some(pattern) = pattern else {
        return Err(invalid("Value cannot be null. (Parameter 'key')"));
    };
    if let Ok(cache) = REGEX_CACHE.lock()
        && let Some(regex) = cache.get(pattern)
    {
        return Ok(regex.clone());
    }
    // .NET refuses `{x,y}` with x > y, which fancy-regex reads as text.
    if let Some(offset) = super::validation::reversed_range_quantifier(pattern) {
        return Err(invalid(format!(
            "Invalid regex pattern '{pattern}': Invalid pattern '{pattern}' at offset {offset}. Illegal {{x,y}} with x > y."
        )));
    }
    let regex = Regex::new(&dotnet_pattern(pattern))
        .map_err(|err| invalid(format!("Invalid regex pattern '{pattern}': {err}")))?;
    if let Ok(mut cache) = REGEX_CACHE.lock() {
        cache.insert(pattern.to_owned(), regex.clone());
    }
    Ok(regex)
}

/// `RegexIsMatch`: a match that exhausts the backtracking budget is
/// upstream's timeout.
fn regex_is_match(regex: &Regex, pattern: &str, value: &str) -> Result<bool, EngineError> {
    regex.is_match(value).map_err(|_| {
        EngineError::Evaluation(format!(
            "Regex pattern '{pattern}' timed out after 1000ms. Simplify it - it backtracks excessively on this library's data."
        ))
    })
}

fn null_argument(name: &str) -> EngineError {
    EngineError::Evaluation(format!("Value cannot be null. (Parameter '{name}')"))
}

/// `AnyItemContains`: any element contains `value`, `OrdinalIgnoreCase`;
/// upstream throws on a null value when there is an element to test.
///
/// # Errors
///
/// [`EngineError::Evaluation`] for a null value and a non-empty list.
pub fn any_item_contains(list: &[String], value: Option<&str>) -> Result<bool, EngineError> {
    if list.is_empty() {
        return Ok(false);
    }
    let value = ordinal_ignore_case_key(value.ok_or_else(|| null_argument("value"))?);
    Ok(list
        .iter()
        .any(|s| ordinal_ignore_case_key(s).contains(&value)))
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    ordinal_ignore_case_key(haystack).contains(&ordinal_ignore_case_key(needle))
}

/// `AnyItemEquals`: any element equals `value`, `OrdinalIgnoreCase`.
#[must_use]
pub fn any_item_equals(list: &[String], value: Option<&str>) -> bool {
    value.is_some_and(|v| list.iter().any(|s| equals_ordinal_ignore_case(s, v)))
}

/// `AnyCollectionEquals` and `AnyPlaylistEquals`: any element equals
/// `value`, as it is or with the configured affixes stripped.
#[must_use]
pub fn any_container_equals(list: &[String], value: Option<&str>, affixes: &NameAffixes) -> bool {
    value.is_some_and(|v| {
        list.iter().any(|s| {
            equals_ordinal_ignore_case(s, v) || equals_ordinal_ignore_case(&affixes.strip(s), v)
        })
    })
}

/// `OnlyItemEquals`, and with `affixes` `OnlyCollectionEquals` and
/// `OnlyPlaylistEquals`: the list's one non-empty element equals `value`.
#[must_use]
pub fn only_item_equals(
    list: &[String],
    value: Option<&str>,
    affixes: Option<&NameAffixes>,
) -> bool {
    let mut items = list.iter().filter(|s| !s.is_empty());
    let (Some(item), None) = (items.next(), items.next()) else {
        return false;
    };
    let Some(value) = value else {
        return false;
    };
    equals_ordinal_ignore_case(item, value)
        || affixes.is_some_and(|a| equals_ordinal_ignore_case(&a.strip(item), value))
}

/// `AnyRegexMatch`: any element matches; an empty list tests the empty
/// string.
///
/// # Errors
///
/// [`EngineError::Evaluation`] when the pattern is invalid or a match times
/// out.
pub fn any_regex_match(list: &[String], pattern: Option<&str>) -> Result<bool, EngineError> {
    let regex = get_or_create_regex(pattern).map_err(|err| {
        EngineError::Evaluation(format!(
            "Invalid regex pattern '{}': {err}",
            pattern.unwrap_or_default()
        ))
    })?;
    let pattern = pattern.unwrap_or_default();
    if list.is_empty() {
        return regex_is_match(&regex, pattern, "");
    }
    for item in list {
        if regex_is_match(&regex, pattern, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `Split(';', RemoveEmptyEntries)`, trimmed, the empty ones dropped.
fn list_entries(target: &str) -> Vec<String> {
    target
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(ordinal_ignore_case_key)
        .collect()
}

/// `StringIsInList`: the field contains any `;`-separated entry, any case.
#[must_use]
pub fn string_is_in_list(field: Option<&str>, target: Option<&str>) -> bool {
    let (Some(field), Some(target)) = (field, target) else {
        return false;
    };
    if field.is_empty() || target.is_empty() {
        return false;
    }
    let field = ordinal_ignore_case_key(field);
    list_entries(target)
        .iter()
        .any(|entry| field.contains(entry.as_str()))
}

/// `AnyItemIsInList`: any element contains any `;`-separated entry, any
/// case.
#[must_use]
pub fn any_item_is_in_list(list: &[String], target: Option<&str>) -> bool {
    let Some(target) = target.filter(|t| !t.is_empty()) else {
        return false;
    };
    let entries = list_entries(target);
    !entries.is_empty()
        && list.iter().any(|item| {
            let item = ordinal_ignore_case_key(item);
            entries.iter().any(|entry| item.contains(entry.as_str()))
        })
}

/// `NameEqualsWithContainerBaseName`: the name equals the value, or the item
/// is a collection or playlist whose name does with the affixes stripped.
#[must_use]
pub fn name_equals_with_container_base_name(
    name: &str,
    item_type: &str,
    target: &str,
    affixes: &NameAffixes,
) -> bool {
    equals_ordinal_ignore_case(name, target)
        || (is_container_type(item_type)
            && equals_ordinal_ignore_case(&affixes.strip(name), target))
}

fn build_expr(
    r: &Expression,
    default_user_id: &str,
    affixes: &Arc<NameAffixes>,
) -> Result<Eval, EngineError> {
    let name = r.member();
    if Expression::is_user_specific_field(name) {
        let effective = r.user_id.as_deref().unwrap_or(default_user_id);
        if effective.is_empty() {
            return Err(invalid(format!(
                "User-specific field '{name}' requires a valid user ID, but no user ID was provided and no default user ID is available."
            )));
        }
        let user: Arc<str> = normalize_user_id(effective).into();
        if let Some(expr) = parent_aware_favorite(r, &user)? {
            return Ok(expr);
        }
        return user_specific(r, &user);
    }
    if let Some(expr) = parent_aware_list(r)? {
        return Ok(expr);
    }
    if name == "LibraryName" {
        return string_enumerable(r, |o| &o.library_names[..], affixes);
    }
    if name == "AudioLanguages" && r.only_default_audio_language == Some(true) {
        return string_enumerable(r, |o| &o.default_audio_languages[..], affixes);
    }
    if name == "Name"
        && matches!(r.operator.as_deref(), Some("Equal" | "NotEqual"))
        && let Some(target) = r.target_value.clone().filter(|t| !t.is_empty())
    {
        let affixes = Arc::clone(affixes);
        let equals = pure(move |o| {
            name_equals_with_container_base_name(&o.name, &o.item_type, &target, &affixes)
        });
        return Ok(if r.operator.as_deref() == Some("Equal") {
            equals
        } else {
            not(equals)
        });
    }
    let member = property_or_field(name)?;
    match member {
        Member::Text(read) if fields::is_resolution_field(name) => resolution(r, read),
        Member::Text(read) if fields::is_aspect_ratio_field(name) => aspect_ratio_expr(r, read),
        Member::NullableInt(read) => nullable_number(r, NullableRead::Int(read)),
        Member::NullableFloat(read) => nullable_number(r, NullableRead::Float(read)),
        Member::Text(read) => string_expr(r, read),
        Member::Bool(read) => {
            let operator = r.operator.as_deref();
            if !matches!(operator, Some("Equal" | "NotEqual")) {
                return Err(invalid(format!(
                    "Operator '{}' is not supported for boolean field '{name}'. Supported operators: {}",
                    operator.unwrap_or_default(),
                    fields::supported_operators_string(name)
                )));
            }
            let value = validate_and_parse_boolean_value(r.target_value.as_deref(), name)?;
            let equal = operator == Some("Equal");
            Ok(pure(move |o| (read(o) == value) == equal))
        }
        Member::Double(read) if fields::is_date_field(name) => date_expr(r, read),
        Member::List(read) => string_enumerable(r, read, affixes),
        Member::Dictionary => generic_enumerable(r),
        Member::Int(read) => {
            let cmp = standard_comparison(r, member)?;
            let target = standard_target(r)?;
            let target = parse_int(&target).ok_or_else(|| format_exception(&target))?;
            Ok(pure(move |o| cmp.apply(read(o), target)))
        }
        Member::Float(read) => {
            let cmp = standard_comparison(r, member)?;
            let target = standard_target(r)?;
            let target: f32 =
                invariant_float::parse(&target).ok_or_else(|| format_exception(&target))?;
            Ok(pure(move |o| cmp.apply(read(o), target)))
        }
        Member::Double(read) => standard_double(r, read, member),
    }
}

fn format_exception(value: &str) -> EngineError {
    invalid(format!(
        "The input string '{value}' was not in a correct format."
    ))
}

/// `BuildParentAwareListExpression`: `Tags`, `Studios` and `Genres` with
/// their parent options.
fn parent_aware_list(r: &Expression) -> Result<Option<Eval>, EngineError> {
    type Read = fn(&Operand) -> &[String];
    let (base, parent, only_parent, include_parent): (Read, Read, bool, bool) = match r.member() {
        "Tags" => (
            |o| &o.tags[..],
            |o| &o.parent_tags[..],
            r.only_parent_tags == Some(true),
            r.include_parent_tags_effective(),
        ),
        "Studios" => (
            |o| &o.studios[..],
            |o| &o.parent_studios[..],
            r.only_parent_studios == Some(true),
            r.include_parent_studios_effective(),
        ),
        "Genres" => {
            if r.only_album_genres == Some(true) {
                return combined_string_enumerable(r, &[|o| &o.parent_album_genres[..]]).map(Some);
            }
            (
                |o| &o.genres[..],
                |o| &o.parent_genres[..],
                r.only_parent_genres == Some(true),
                r.include_parent_genres_effective(),
            )
        }
        _ => return Ok(None),
    };
    if only_parent {
        if include_parent {
            return combined_string_enumerable(r, &[parent]).map(Some);
        }
        return Ok(Some(constant(false)));
    }
    if include_parent {
        return combined_string_enumerable(r, &[base, parent]).map(Some);
    }
    Ok(None)
}

/// `BuildCombinedStringEnumerableExpression`: the rule on each field, ANDed
/// for a negative operator, ORed otherwise.
fn combined_string_enumerable(
    r: &Expression,
    reads: &[fn(&Operand) -> &[String]],
) -> Result<Eval, EngineError> {
    // Only Collections and Playlists strip affixes, and neither comes here.
    let affixes = Arc::new(NameAffixes::default());
    let negative = matches!(
        r.operator.as_deref(),
        Some("NotEqual" | "NotContains" | "IsNotIn")
    );
    let mut combined: Option<Eval> = None;
    for read in reads {
        let expr = string_enumerable(r, *read, &affixes)?;
        combined = Some(match combined {
            None => expr,
            Some(left) if negative => and_also(left, expr),
            Some(left) => or_else(left, expr),
        });
    }
    combined.ok_or_else(|| invalid("At least one field name is required (Parameter 'fieldNames')"))
}

/// `BuildParentAwareFavoriteExpression`.
fn parent_aware_favorite(r: &Expression, user: &Arc<str>) -> Result<Option<Eval>, EngineError> {
    if r.member() != "IsFavorite" {
        return Ok(None);
    }
    let only_parent = r.only_parent_favorite == Some(true);
    let include_parent = r.include_parent_favorite == Some(true);
    if only_parent && !include_parent {
        return Ok(Some(constant(false)));
    }
    if !include_parent {
        return Ok(None);
    }
    let parent_expr = user_specific_boolean(r, user, Operand::parent_is_favorite_by_user)?;
    if only_parent {
        return Ok(Some(parent_expr));
    }
    let item_expr = user_specific(r, user)?;
    let wants_favorite = (r.operator.as_deref() == Some("Equal"))
        == validate_and_parse_boolean_value(r.target_value.as_deref(), r.member())?;
    Ok(Some(if wants_favorite {
        or_else(item_expr, parent_expr)
    } else {
        and_also(item_expr, parent_expr)
    }))
}

/// `BuildUserSpecificExpression`.
fn user_specific(r: &Expression, user: &Arc<str>) -> Result<Eval, EngineError> {
    let name = r.member();
    let accessor = if name == "IsPlayed" {
        "PlaybackStatus"
    } else {
        name
    };
    let Some(member) = user_member(accessor) else {
        return Err(invalid(format!(
            "UserSpecificField is null or empty for field '{name}'"
        )));
    };
    match member {
        UserMember::Bool(read) => user_specific_boolean(r, user, read),
        UserMember::Int(read) => {
            let raw = r.target_value.as_deref().unwrap_or_default();
            if raw.trim().is_empty() {
                return Err(invalid(format!(
                    "Integer comparison requires a valid numeric value for field '{name}', but got: '{raw}'"
                )));
            }
            let target = parse_int(raw).ok_or_else(|| {
                invalid(format!(
                    "Invalid integer value '{raw}' for field '{name}'. Expected a valid number."
                ))
            })?;
            let cmp = comparison(r.operator.as_deref(), || {
                format!(
                    "Operator '{}' is not supported for integer user-specific field '{name}'. Supported operators: {}",
                    r.operator.as_deref().unwrap_or_default(),
                    fields::supported_operators_string(name)
                )
            })?;
            let user = Arc::clone(user);
            Ok(pure(move |o| cmp.apply(read(o, &user), target)))
        }
        UserMember::Double(read) if name == "LastPlayedDate" => {
            let main = {
                let user = Arc::clone(user);
                date_for_method_call(r, move |o| read(o, &user))?
            };
            let user = Arc::clone(user);
            let played = pure(move |o| read(o, &user) != -1.0);
            Ok(and_also(played, main))
        }
        UserMember::Double(read) if name == "Rating" => {
            let raw = r.target_value.as_deref().unwrap_or_default();
            let value = parse_float_style::<f64>(raw)
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    invalid(format!(
                        "Invalid numeric value '{raw}' for field '{name}'. Expected a decimal number."
                    ))
                })?;
            let cmp = comparison(r.operator.as_deref(), || {
                format!(
                    "Operator '{}' is not supported for numeric user-specific field '{name}'. Supported operators: {}",
                    r.operator.as_deref().unwrap_or_default(),
                    fields::supported_operators_string(name)
                )
            })?;
            let user = Arc::clone(user);
            Ok(pure(move |o| {
                let rating = read(o, &user);
                rating >= 0.0 && cmp.apply(rating, value)
            }))
        }
        UserMember::Double(_) => Err(invalid(format!(
            "User-specific method 'Get{accessor}ByUser' returns unsupported type 'Double' for field '{name}'"
        ))),
        UserMember::Text(read) => {
            let operator = r.operator.as_deref();
            if !matches!(operator, Some("Equal" | "NotEqual")) {
                return Err(invalid(format!(
                    "Operator '{}' is not supported for string user-specific field '{name}'. Supported operators: {}",
                    operator.unwrap_or_default(),
                    fields::supported_operators_string(name)
                )));
            }
            let raw = r.target_value.as_deref().unwrap_or_default();
            if raw.trim().is_empty() {
                return Err(invalid(format!(
                    "String comparison requires a valid value for field '{name}', but got: '{raw}'"
                )));
            }
            let mut target = raw.trim().to_owned();
            if name == "IsPlayed"
                && let Some(played) = parse_bool(target.trim_matches('"').trim_matches('\''))
            {
                if played { PLAYED } else { UNPLAYED }.clone_into(&mut target);
            }
            let equal = operator == Some("Equal");
            let user = Arc::clone(user);
            Ok(pure(move |o| {
                equals_ordinal_ignore_case(read(o, &user), &target) == equal
            }))
        }
    }
}

/// `BuildUserSpecificBooleanExpression`.
fn user_specific_boolean(
    r: &Expression,
    user: &Arc<str>,
    read: fn(&Operand, &str) -> bool,
) -> Result<Eval, EngineError> {
    let name = r.member();
    let operator = r.operator.as_deref();
    if !matches!(operator, Some("Equal" | "NotEqual")) {
        return Err(invalid(format!(
            "Operator '{}' is not supported for boolean user-specific field '{name}'. Supported operators: {}",
            operator.unwrap_or_default(),
            fields::supported_operators_string(name)
        )));
    }
    let value = validate_and_parse_boolean_value(r.target_value.as_deref(), name)?;
    let equal = operator == Some("Equal");
    let user = Arc::clone(user);
    Ok(pure(move |o| (read(o, &user) == value) == equal))
}

/// `BuildDateExpressionForMethodCall`: a user's last played date.
fn date_for_method_call(
    r: &Expression,
    read: impl Fn(&Operand) -> f64 + Send + Sync + 'static,
) -> Result<Eval, EngineError> {
    let name = r.member();
    match r.operator.as_deref() {
        Some("Weekday") => return weekday_expr(r, read),
        Some("NewerThan" | "OlderThan") => return relative_expr(r, read),
        Some("Equal") => return date_equality(r, read),
        Some("NotEqual") => return date_inequality(r, read),
        _ => {}
    }
    let raw = r.target_value.as_deref().unwrap_or_default();
    if raw.trim().is_empty() {
        return Err(invalid(format!(
            "Date comparison requires a valid date value for field '{name}', but got: '{raw}'"
        )));
    }
    let target = date_timestamp(raw).ok_or_else(|| invalid_date(r))?;
    let cmp = match r.operator.as_deref() {
        Some("After") => Cmp::GreaterThan,
        Some("Before") => Cmp::LessThan,
        operator => comparison(operator, || {
            format!(
                "Operator '{}' is not currently supported for user-specific LastPlayedDate field. Supported operators: {}",
                operator.unwrap_or_default(),
                fields::supported_operators_string(name)
            )
        })?,
    };
    Ok(pure(move |o| cmp.apply(read(o), target)))
}

/// The registry's operators for the field, or upstream's message naming
/// them.
fn require_allowed(r: &Expression, kind: &str) -> Result<(), EngineError> {
    let name = r.member();
    let operator = r.operator.as_deref().unwrap_or_default();
    if fields::operators_for_field(name).contains(&operator) && r.operator.is_some() {
        return Ok(());
    }
    Err(invalid(format!(
        "Operator '{operator}' is not supported for {kind}'{name}'. Supported operators: {}",
        fields::supported_operators_string(name)
    )))
}

/// `BuildResolutionExpression`: a valid resolution compared by height.
fn resolution(r: &Expression, read: fn(&Operand) -> &str) -> Result<Eval, EngineError> {
    require_allowed(r, "resolution field ")?;
    let raw = r.target_value.as_deref().unwrap_or_default();
    let target = fields::height_for_resolution(raw);
    if target == -1 {
        return Err(invalid(format!(
            "Invalid resolution value '{raw}' for field '{}'. Expected one of: {}",
            r.member(),
            fields::resolution_values().collect::<Vec<_>>().join(", ")
        )));
    }
    let cmp = Cmp::from_operator(r.operator.as_deref().unwrap_or_default()).ok_or_else(|| {
        invalid(format!(
            "Operator '{}' is not supported for resolution field '{}'. Supported operators: {}",
            r.operator.as_deref().unwrap_or_default(),
            r.member(),
            fields::supported_operators_string(r.member())
        ))
    })?;
    Ok(pure(move |o| {
        let height = fields::height_for_resolution(read(o));
        height > 0 && cmp.apply(height, target)
    }))
}

/// `BuildAspectRatioExpression`.
fn aspect_ratio_expr(r: &Expression, read: fn(&Operand) -> &str) -> Result<Eval, EngineError> {
    require_allowed(r, "aspect-ratio field ")?;
    let operator = r.operator.clone().unwrap_or_default();
    if operator == "MatchRegex" {
        let regex = get_or_create_regex(r.target_value.as_deref())?;
        let pattern = r.target_value.clone().unwrap_or_default();
        return Ok(Box::new(move |o| {
            let value = read(o);
            Ok(aspect_ratio::is_valid(value) && regex_is_match(&regex, &pattern, value)?)
        }));
    }
    let raw = r.target_value.clone().unwrap_or_default();
    let list = matches!(operator.as_str(), "IsIn" | "IsNotIn");
    let valid = if list {
        aspect_ratio::is_valid_list(&raw)
    } else {
        aspect_ratio::is_valid(&raw)
    };
    if !valid {
        let expected = if list {
            "a non-empty list of width:height ratios"
        } else {
            "a width:height ratio"
        };
        return Err(invalid(format!(
            "Invalid aspect ratio value '{raw}' for field '{}'. Expected {expected}, for example 16:9 or 2.35:1.",
            r.member()
        )));
    }
    Ok(pure(move |o| {
        aspect_ratio::evaluate(read(o), &raw, &operator)
    }))
}

/// A nullable number member.
#[derive(Clone, Copy)]
enum NullableRead {
    Int(fn(&Operand) -> Option<i32>),
    Float(fn(&Operand) -> Option<f32>),
}

/// `BuildNullableNumberExpression`: a value, compared.
fn nullable_number(r: &Expression, read: NullableRead) -> Result<Eval, EngineError> {
    require_allowed(r, "field ")?;
    let raw = r.target_value.as_deref().unwrap_or_default();
    let bad = || {
        invalid(format!(
            "Invalid numeric value '{raw}' for field '{}'. Expected a number.",
            r.member()
        ))
    };
    let cmp = Cmp::from_operator(r.operator.as_deref().unwrap_or_default()).ok_or_else(|| {
        invalid(format!(
            "Operator '{}' is not supported for field '{}'. Supported operators: {}",
            r.operator.as_deref().unwrap_or_default(),
            r.member(),
            fields::supported_operators_string(r.member())
        ))
    });
    match read {
        NullableRead::Int(read) => {
            let target = r
                .target_value
                .as_deref()
                .and_then(parse_int)
                .ok_or_else(bad)?;
            let cmp = cmp?;
            Ok(pure(move |o| read(o).is_some_and(|v| cmp.apply(v, target))))
        }
        NullableRead::Float(read) => {
            let target = r
                .target_value
                .as_deref()
                .and_then(parse_float_style::<f32>)
                .filter(|v| v.is_finite())
                .ok_or_else(bad)?;
            let cmp = cmp?;
            Ok(pure(move |o| read(o).is_some_and(|v| cmp.apply(v, target))))
        }
    }
}

/// `BuildStringExpression`.
fn string_expr(r: &Expression, read: fn(&Operand) -> &str) -> Result<Eval, EngineError> {
    require_allowed(r, "string field ")?;
    let target = r.target_value.clone();
    Ok(match r.operator.as_deref().unwrap_or_default() {
        "Equal" => pure(move |o| {
            target
                .as_deref()
                .is_some_and(|t| equals_ordinal_ignore_case(read(o), t))
        }),
        "NotEqual" => pure(move |o| {
            !target
                .as_deref()
                .is_some_and(|t| equals_ordinal_ignore_case(read(o), t))
        }),
        operator @ ("Contains" | "NotContains") => {
            let negate = operator == "NotContains";
            Box::new(move |o| {
                let target = target.as_deref().ok_or_else(|| null_argument("value"))?;
                Ok(contains_ignore_case(read(o), target) != negate)
            })
        }
        "MatchRegex" => {
            let regex = get_or_create_regex(target.as_deref())?;
            let pattern = target.unwrap_or_default();
            Box::new(move |o| regex_is_match(&regex, &pattern, read(o)))
        }
        "IsIn" => pure(move |o| string_is_in_list(Some(read(o)), target.as_deref())),
        "IsNotIn" => pure(move |o| !string_is_in_list(Some(read(o)), target.as_deref())),
        operator => {
            return Err(invalid(format!(
                "Operator '{operator}' is not supported for string field '{}'",
                r.member()
            )));
        }
    })
}

/// `BuildDateExpression`: the unknown-date handling of `ReleaseDate` and
/// `LastEpisodeAirDate`, then [`standard_date`].
fn date_expr(r: &Expression, read: fn(&Operand) -> f64) -> Result<Eval, EngineError> {
    let main = standard_date(r, read)?;
    if matches!(r.member(), "ReleaseDate" | "LastEpisodeAirDate") {
        if r.include_unknown_dates == Some(true) {
            return Ok(or_else(pure(move |o| read(o) == 0.0), main));
        }
        return Ok(and_also(pure(move |o| read(o) != 0.0), main));
    }
    Ok(main)
}

/// `BuildStandardDateExpression`.
fn standard_date(r: &Expression, read: fn(&Operand) -> f64) -> Result<Eval, EngineError> {
    let name = r.member();
    match r.operator.as_deref() {
        Some("Weekday") => return weekday_expr(r, read),
        Some("NewerThan" | "OlderThan") => return relative_expr(r, read),
        _ => {}
    }
    let raw = r.target_value.as_deref().unwrap_or_default();
    if raw.trim().is_empty() {
        return Err(invalid(format!(
            "Date comparison requires a valid date value for field '{name}', but got: '{raw}'"
        )));
    }
    let target = date_timestamp(raw).ok_or_else(|| invalid_date(r))?;
    let cmp = match r.operator.as_deref() {
        Some("Equal") => return date_equality(r, read),
        Some("NotEqual") => return date_inequality(r, read),
        Some("After") => Cmp::GreaterThan,
        Some("Before") => Cmp::LessThan,
        operator => comparison(operator, || {
            format!(
                "Operator '{}' is not supported for date field '{name}'. Supported operators: {}",
                operator.unwrap_or_default(),
                fields::supported_operators_string(name)
            )
        })?,
    };
    Ok(pure(move |o| cmp.apply(read(o), target)))
}

/// `BuildStringEnumerableExpression`: membership on a list of strings.
fn string_enumerable(
    r: &Expression,
    read: fn(&Operand) -> &[String],
    affixes: &Arc<NameAffixes>,
) -> Result<Eval, EngineError> {
    let target = r.target_value.clone();
    let operator = r.operator.as_deref().unwrap_or_default();
    Ok(match operator {
        "Equal" | "NotEqual" => {
            let equal = operator == "Equal";
            if matches!(r.member(), "Collections" | "Playlists") {
                let affixes = Arc::clone(affixes);
                pure(move |o| any_container_equals(read(o), target.as_deref(), &affixes) == equal)
            } else {
                pure(move |o| any_item_equals(read(o), target.as_deref()) == equal)
            }
        }
        "Contains" | "NotContains" => {
            let negate = operator == "NotContains";
            Box::new(move |o| Ok(any_item_contains(read(o), target.as_deref())? != negate))
        }
        "IsIn" => pure(move |o| any_item_is_in_list(read(o), target.as_deref())),
        "IsNotIn" => pure(move |o| !any_item_is_in_list(read(o), target.as_deref())),
        "MatchRegex" => Box::new(move |o| any_regex_match(read(o), target.as_deref())),
        _ => {
            return Err(invalid(format!(
                "Operator '{operator}' is not supported for string IEnumerable field '{}'. Supported operators: {}",
                r.member(),
                fields::supported_operators_string(r.member())
            )));
        }
    })
}

/// `BuildGenericEnumerableExpression` on a per-user dictionary: `Contains`
/// converts the value to a key-value pair, which throws; nothing else
/// applies.
fn generic_enumerable(r: &Expression) -> Result<Eval, EngineError> {
    if matches!(r.operator.as_deref(), Some("Contains" | "NotContains")) {
        return Err(invalid(
            "Invalid cast from 'System.String' to 'System.Collections.Generic.KeyValuePair`2'.",
        ));
    }
    Err(invalid(format!(
        "Operator '{}' is not supported for generic IEnumerable field '{}'. Supported operators: {}",
        r.operator.as_deref().unwrap_or_default(),
        r.member(),
        fields::supported_operators_string(r.member())
    )))
}

/// Whether the rule is a runtime in seconds (`RuntimeUnit` `seconds`).
fn runtime_in_seconds(r: &Expression) -> bool {
    r.member() == "RuntimeMinutes"
        && r.runtime_unit
            .as_deref()
            .is_some_and(|u| equals_ordinal_ignore_case(u, "seconds"))
}

/// `ParseNonNegativeSeconds`.
fn non_negative_seconds(value: Option<&str>) -> Result<f64, EngineError> {
    value
        .and_then(parse_float_style::<f64>)
        .filter(|s| s.is_finite() && *s >= 0.0)
        .ok_or_else(|| {
            invalid(format!(
                "Invalid runtime seconds value '{}'. Expected a non-negative decimal number.",
                value.unwrap_or_default()
            ))
        })
}

/// The comparison of `BuildStandardOperatorExpression`.
fn standard_comparison(r: &Expression, member: Member) -> Result<Cmp, EngineError> {
    comparison(r.operator.as_deref(), || {
        format!(
            "Operator '{}' is not supported for field '{}' of type '{}'. Supported operators: {}",
            r.operator.as_deref().unwrap_or_default(),
            r.member(),
            member.type_name(),
            fields::supported_operators_string(r.member())
        )
    })
}

/// The value `Convert.ChangeType` reads for an `int` or `float` member; a
/// null value cannot become a number.
fn standard_target(r: &Expression) -> Result<String, EngineError> {
    r.target_value
        .clone()
        .ok_or_else(|| invalid("Null object cannot be converted to a value type."))
}

/// `BuildStandardOperatorExpression` on a `double`: the runtime-in-seconds
/// range, or a comparison.
fn standard_double(
    r: &Expression,
    read: fn(&Operand) -> f64,
    member: Member,
) -> Result<Eval, EngineError> {
    if runtime_in_seconds(r) && matches!(r.operator.as_deref(), Some("Equal" | "NotEqual")) {
        let seconds = non_negative_seconds(r.target_value.as_deref())?;
        let lower = (seconds - 0.5).max(0.0) / 60.0;
        let upper = (seconds + 0.5) / 60.0;
        let equal = r.operator.as_deref() == Some("Equal");
        return Ok(pure(move |o| {
            let value = read(o);
            if equal {
                value >= lower && value < upper
            } else {
                value < lower || value >= upper
            }
        }));
    }
    let cmp = standard_comparison(r, member)?;
    let target = if runtime_in_seconds(r) {
        non_negative_seconds(r.target_value.as_deref())? / 60.0
    } else {
        let raw = standard_target(r)?;
        invariant_float::parse(&raw).ok_or_else(|| format_exception(&raw))?
    };
    Ok(pure(move |o| cmp.apply(read(o), target)))
}

#[cfg(test)]
mod tests;
