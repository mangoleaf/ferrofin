// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! What a list must satisfy before it is saved (`Utilities/InputValidator`),
//! and the controller's own checks and normalisations of a submitted list
//! (`SmartListController.IsValidRegexPattern`, `NormalizeUserId`,
//! `NormalizeAndValidateUserPlaylists` and its regex pass).
//!
//! Upstream's `SmartListValidationResult` is a [`Result`] here: `Ok(())`
//! for `Success()`, `Err(message)` for `Failure(message)`. Lengths are
//! counted in UTF-16 units, as .NET's `string.Length` counts them.
//!
//! Upstream also keeps SQL-injection and XSS pattern sets
//! (`ContainsSqlInjection`, `ContainsXss`) that nothing calls: rule values are
//! media search terms, never SQL or HTML. They are not ported.

use fancy_regex::Regex;
use uuid::Uuid;

use super::model::{
    ExpressionSet, MEDIA_TYPES, RandomGroupSelectionDto, SmartListDto, SmartListType,
    SmartPlaylistDto, UserPlaylistMapping, is_container_type,
};
use super::playlists::expand_all_users;
use crate::intro_skipper::dotnet_pattern;

/// A validation's outcome: `Err` carries the message the caller shows.
pub type Validation = Result<(), String>;

const MAX_NAME_LENGTH: usize = 500;
const MAX_STRING_VALUE_LENGTH: usize = 2000;
const MAX_REGEX_PATTERN_LENGTH: usize = 1000;
const MAX_FIELD_NAME_LENGTH: usize = 100;
const MAX_OPERATOR_LENGTH: usize = 50;
const MAX_EXPRESSION_SETS_COUNT: usize = 100;
const MAX_EXPRESSIONS_PER_SET: usize = 100;
const MAX_MEDIA_TYPES_COUNT: usize = 50;
const MAX_SCHEDULES_COUNT: usize = 100;
const MAX_TAGS_COUNT: usize = 100;
const MAX_TAG_LENGTH: usize = 100;

/// The path-traversal sequences a name may not hold, compared ignoring
/// ASCII case (`PathTraversalPatterns`).
const PATH_TRAVERSAL_PATTERNS: &[&str] = &["../", "..\\", "%2e%2e/", "%2e%2e\\"];

/// The characters Jellyfin core replaces with a space when it names a
/// collection's or playlist's folder (`ManagedFileSystem._invalidPathCharacters`
/// without the control characters, which [`char::is_control`] covers).
const JELLYFIN_SANITIZED_CHARS: &[char] = &['"', '<', '>', '|', ':', '*', '?', '\\', '/'];

/// `string.Length`: UTF-16 units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `string.IsNullOrWhiteSpace`.
fn is_null_or_white_space(text: Option<&str>) -> bool {
    text.is_none_or(|t| t.trim().is_empty())
}

/// `ValidateName`: a list's name, as the folder Jellyfin core derives from
/// it must still be a real name.
///
/// # Errors
///
/// The reason the name is refused.
pub fn validate_name(name: Option<&str>) -> Validation {
    let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
        return Err("List name cannot be empty".to_owned());
    };
    if utf16_len(name) > MAX_NAME_LENGTH {
        return Err(format!(
            "List name cannot exceed {MAX_NAME_LENGTH} characters"
        ));
    }
    if contains_path_traversal(name) {
        return Err("List name contains invalid characters".to_owned());
    }
    if name.chars().any(char::is_control) {
        return Err("List name contains invalid control characters".to_owned());
    }
    let folder_name = sanitized_folder_name(name);
    if folder_name.is_empty() {
        return Err(
            "List name must contain at least one character that is valid in a file name".to_owned(),
        );
    }
    if folder_name == "." || folder_name == ".." {
        return Err("List name cannot be '.' or '..'".to_owned());
    }
    // Windows drops a segment's trailing dots.
    if folder_name.trim_end_matches('.').trim().is_empty() {
        return Err(
            "List name must contain at least one character that is valid in a file name".to_owned(),
        );
    }
    Ok(())
}

/// `SanitizedFolderName`: the name with every character core rewrites
/// replaced by a space, trimmed.
fn sanitized_folder_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if JELLYFIN_SANITIZED_CHARS.contains(&c) || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// `NamesResolveToSameFolder`: whether core would give both names the same
/// folder (`OrdinalIgnoreCase` over the sanitized names).
#[must_use]
pub fn names_resolve_to_same_folder(first: &str, second: &str) -> bool {
    ferrofin_util::string_extensions::equals_ordinal_ignore_case(
        &sanitized_folder_name(first),
        &sanitized_folder_name(second),
    )
}

/// `BuildCollectionNameConflictDetail`: the message for a collection name
/// another collection already holds, or would share a folder with.
#[must_use]
pub fn build_collection_name_conflict_detail(
    candidate_formatted: &str,
    existing_formatted: &str,
) -> String {
    if ferrofin_util::string_extensions::equals_ordinal_ignore_case(
        candidate_formatted,
        existing_formatted,
    ) {
        return format!(
            "A collection named '{candidate_formatted}' already exists. Jellyfin does not allow multiple collections with the same name."
        );
    }
    format!(
        "A collection named '{existing_formatted}' already exists, and Jellyfin replaces the characters \" < > | : * ? \\ / with spaces when it creates the collection folder - so '{candidate_formatted}' would end up sharing that same collection. Choose a name that differs by more than those characters."
    )
}

/// `ValidateStringValue`: a rule value; `None` is allowed, and SQL- or
/// HTML-looking text is too (titles hold it).
///
/// # Errors
///
/// A value over 2000 characters, named `field_name`.
pub fn validate_string_value(value: Option<&str>, field_name: &str) -> Validation {
    match value {
        Some(value) if utf16_len(value) > MAX_STRING_VALUE_LENGTH => Err(format!(
            "{field_name} cannot exceed {MAX_STRING_VALUE_LENGTH} characters"
        )),
        _ => Ok(()),
    }
}

/// Compiles `pattern` as the engine does (the .NET translation, then
/// fancy-regex) and tries it on `"test"`; `Err` holds the parser's message,
/// or `None` when the trial exhausted the backtracking budget (upstream's
/// match timeout).
fn try_compile(pattern: &str) -> Result<(), Option<String>> {
    if let Some(offset) = reversed_range_quantifier(pattern) {
        return Err(Some(format!(
            "Invalid pattern '{pattern}' at offset {offset}. Illegal {{x,y}} with x > y."
        )));
    }
    let regex = Regex::new(&dotnet_pattern(pattern))
        .map_err(|err| Some(format!("Invalid pattern '{pattern}': {err}")))?;
    regex.is_match("test").map(|_| ()).map_err(|_| None)
}

/// The offset just past a `{x,y}` quantifier with `x > y`, outside escapes
/// and character classes: .NET refuses one ("Illegal {x,y} with x > y"),
/// where fancy-regex reads it as literal text.
pub(crate) fn reversed_range_quantifier(pattern: &str) -> Option<usize> {
    let units: Vec<u16> = pattern.encode_utf16().collect();
    let digit = |u: u16| (u16::from(b'0')..=u16::from(b'9')).contains(&u);
    let number = |from: usize| -> (usize, Option<u64>) {
        let mut end = from;
        let mut value: Option<u64> = None;
        while end < units.len() && digit(units[end]) {
            let d = u64::from(units[end] - u16::from(b'0'));
            value = Some(value.unwrap_or(0).saturating_mul(10).saturating_add(d));
            end += 1;
        }
        (end, value)
    };
    let mut i = 0;
    let mut in_class = false;
    while i < units.len() {
        let unit = units[i];
        if unit == u16::from(b'\\') {
            i += 2;
            continue;
        }
        if in_class {
            if unit == u16::from(b']') {
                in_class = false;
            }
        } else if unit == u16::from(b'[') {
            in_class = true;
            // A `]` first in the class (after an optional `^`) is literal.
            if units.get(i + 1) == Some(&u16::from(b'^')) {
                i += 1;
            }
            if units.get(i + 1) == Some(&u16::from(b']')) {
                i += 1;
            }
        } else if unit == u16::from(b'{') {
            let (after_low, low) = number(i + 1);
            if let Some(low) = low
                && units.get(after_low) == Some(&u16::from(b','))
            {
                let (after_high, high) = number(after_low + 1);
                if let Some(high) = high
                    && units.get(after_high) == Some(&u16::from(b'}'))
                    && low > high
                {
                    return Some(after_high + 1);
                }
            }
        }
        i += 1;
    }
    None
}

/// `ValidateRegexPattern`: a `MatchRegex` rule's pattern.
///
/// # Errors
///
/// An empty or overlong pattern, one that does not compile (with the
/// parser's message), or one too complex to try.
pub fn validate_regex_pattern(pattern: Option<&str>) -> Validation {
    let Some(pattern) = pattern.filter(|p| !p.trim().is_empty()) else {
        return Err("Regex pattern cannot be empty".to_owned());
    };
    if utf16_len(pattern) > MAX_REGEX_PATTERN_LENGTH {
        return Err(format!(
            "Regex pattern cannot exceed {MAX_REGEX_PATTERN_LENGTH} characters"
        ));
    }
    match try_compile(pattern) {
        Ok(()) => Ok(()),
        Err(Some(message)) => Err(format!("Invalid regex pattern: {message}")),
        Err(None) => {
            Err("Regex pattern is too complex and may cause performance issues".to_owned())
        }
    }
}

/// `FieldNameRegex`: `^[a-zA-Z_][a-zA-Z0-9_]*\z`.
fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `ValidateFieldName`: a syntax check, not a lookup in the field registry.
///
/// # Errors
///
/// An empty or overlong name, or one that is not an ASCII identifier.
pub fn validate_field_name(field_name: Option<&str>) -> Validation {
    let Some(field_name) = field_name.filter(|f| !f.trim().is_empty()) else {
        return Err("Field name cannot be empty".to_owned());
    };
    if utf16_len(field_name) > MAX_FIELD_NAME_LENGTH {
        return Err(format!(
            "Field name cannot exceed {MAX_FIELD_NAME_LENGTH} characters"
        ));
    }
    if !is_identifier(field_name) {
        return Err("Field name must contain only letters, numbers, and underscores, and start with a letter or underscore".to_owned());
    }
    Ok(())
}

/// `ValidateOperator`: letters, digits, `_`, `-` and whitespace
/// (`^[a-zA-Z0-9_\-\s]+$`).
///
/// # Errors
///
/// An empty or overlong operator, or one with any other character.
pub fn validate_operator(operator: Option<&str>) -> Validation {
    let Some(operator) = operator.filter(|o| !o.trim().is_empty()) else {
        return Err("Operator cannot be empty".to_owned());
    };
    if utf16_len(operator) > MAX_OPERATOR_LENGTH {
        return Err(format!(
            "Operator cannot exceed {MAX_OPERATOR_LENGTH} characters"
        ));
    }
    if !operator
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c.is_whitespace())
    {
        return Err("Operator contains invalid characters".to_owned());
    }
    Ok(())
}

/// `ValidateInteger`: `None` is allowed; both bounds are inclusive.
///
/// # Errors
///
/// A value outside a given bound, naming `field_name` and the bound.
pub fn validate_integer(
    value: Option<i32>,
    min: Option<i32>,
    max: Option<i32>,
    field_name: &str,
) -> Validation {
    let Some(value) = value else {
        return Ok(());
    };
    if let Some(min) = min
        && value < min
    {
        return Err(format!("{field_name} must be at least {min}"));
    }
    if let Some(max) = max
        && value > max
    {
        return Err(format!("{field_name} cannot exceed {max}"));
    }
    Ok(())
}

/// `ValidateSmartList`: a submitted list, short-circuiting on the first
/// failure in upstream's order.
///
/// # Errors
///
/// The first problem found.
pub fn validate_smart_list(list: Option<&SmartListDto>) -> Validation {
    let Some(list) = list else {
        return Err("List data is required".to_owned());
    };
    let common = list.common();
    validate_name(Some(&common.name))?;
    if common.media_types.len() > MAX_MEDIA_TYPES_COUNT {
        return Err(format!(
            "Cannot select more than {MAX_MEDIA_TYPES_COUNT} media types"
        ));
    }
    validate_media_type_values(&common.media_types, "media type")?;
    // Gated on the type, not the variant: the user page binds every create
    // body as a playlist and converts it after validation.
    if common.r#type != SmartListType::Collection {
        if let Some(container) = common.media_types.iter().find(|t| is_container_type(t)) {
            return Err(format!(
                "{container} media type is not supported for playlists. Jellyfin playlists can only contain media items - use a smart collection instead."
            ));
        }
        if common.group_into_collections {
            return Err("Group results into collections is not supported for playlists. Jellyfin playlists can only contain media items - use a smart collection instead.".to_owned());
        }
    }
    validate_rule_groups(common.expression_sets.as_deref(), "")?;
    if let SmartListDto::Playlist(playlist) = list {
        validate_bumpers(playlist)?;
    }
    validate_integer(common.max_items, Some(0), Some(100_000), "MaxItems")?;
    validate_integer(
        common.max_play_time_minutes,
        Some(0),
        Some(525_600),
        "MaxPlayTimeMinutes",
    )?;
    validate_random_group_selection(common.random_group_selection.as_ref())?;
    if common
        .schedules
        .as_ref()
        .is_some_and(|s| s.len() > MAX_SCHEDULES_COUNT)
    {
        return Err(format!(
            "Cannot have more than {MAX_SCHEDULES_COUNT} schedules"
        ));
    }
    if common
        .visibility_schedules
        .as_ref()
        .is_some_and(|s| s.len() > MAX_SCHEDULES_COUNT)
    {
        return Err(format!(
            "Cannot have more than {MAX_SCHEDULES_COUNT} visibility schedules"
        ));
    }
    if let Some(tags) = &common.tags {
        if tags.len() > MAX_TAGS_COUNT {
            return Err(format!("Cannot have more than {MAX_TAGS_COUNT} tags"));
        }
        for tag in tags {
            if tag.trim().is_empty() {
                return Err("Tags cannot be empty or whitespace".to_owned());
            }
            if utf16_len(tag) > MAX_TAG_LENGTH {
                return Err(format!("Tags cannot exceed {MAX_TAG_LENGTH} characters"));
            }
            if tag.chars().any(char::is_control) {
                return Err("Tags cannot contain control characters".to_owned());
            }
        }
    }
    Ok(())
}

/// The bumper branch of `ValidateSmartList` (playlists only).
fn validate_bumpers(playlist: &SmartPlaylistDto) -> Validation {
    let Some(bumpers) = &playlist.bumpers else {
        return Ok(());
    };
    validate_integer(
        Some(bumpers.interval),
        Some(1),
        Some(10_000),
        "Bumper interval",
    )?;
    validate_integer(
        Some(bumpers.break_size),
        Some(1),
        Some(super::model::BumperConfigDto::MAX_BREAK_SIZE),
        "Bumpers per break",
    )?;
    let sets = bumpers.expression_sets.as_deref().unwrap_or_default();
    if bumpers.alternate_rule_groups
        && sets.len() > 1
        && usize::try_from(bumpers.break_size).unwrap_or(0) < sets.len()
    {
        return Err("Bumpers per break must be at least the number of bumper rule groups when taking turns between them".to_owned());
    }
    let media_types = bumpers.media_types.as_deref().unwrap_or_default();
    if !sets.is_empty() && media_types.is_empty() {
        return Err("Bumpers require at least one media type".to_owned());
    }
    validate_media_type_values(media_types, "bumper media type")?;
    if let Some(unsupported) = media_types.iter().find(|t| {
        matches!(
            t.as_str(),
            "Series" | "Season" | "MusicAlbum" | "LiveTvChannel"
        ) || is_container_type(t)
    }) {
        return Err(format!(
            "{unsupported} media type is not supported for bumpers. Bumpers are woven into playlists, which cannot contain {unsupported} items."
        ));
    }
    let order = bumpers.bumper_order.as_str();
    if !order.is_empty() && !matches!(order, "Random" | "Name" | "ReleaseDate") {
        return Err(format!(
            "Invalid bumper order '{order}'. Allowed values: Random, Name, ReleaseDate"
        ));
    }
    validate_rule_groups(bumpers.expression_sets.as_deref(), "Bumpers")
}

/// `ValidateRandomGroupSelection`: checked only while enabled.
fn validate_random_group_selection(selection: Option<&RandomGroupSelectionDto>) -> Validation {
    let Some(selection) = selection.filter(|s| s.enabled) else {
        return Ok(());
    };
    let group_by = selection.group_by.as_deref();
    if is_null_or_white_space(group_by) {
        return Err(
            "RandomGroupSelection.GroupBy is required when random group selection is enabled"
                .to_owned(),
        );
    }
    if !RandomGroupSelectionDto::is_supported_group_by_field(group_by) {
        return Err(format!(
            "Invalid RandomGroupSelection.GroupBy value: {}",
            group_by.unwrap_or_default()
        ));
    }
    validate_integer(
        selection.minimum_items,
        Some(0),
        Some(100_000),
        "RandomGroupSelection.MinimumItems",
    )
}

/// `ValidateMediaTypeValues`: every name a known media type (ordinal).
fn validate_media_type_values(types: &[String], label: &str) -> Validation {
    let invalid: Vec<&str> = types
        .iter()
        .map(String::as_str)
        .filter(|t| !MEDIA_TYPES.contains(t))
        .collect();
    if invalid.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Invalid {label}(s): {}. Allowed types: {}",
        invalid.join(", "),
        MEDIA_TYPES.join(", ")
    ))
}

/// `ValidateRuleGroups`: the group count, then every rule.
fn validate_rule_groups(sets: Option<&[ExpressionSet]>, label: &str) -> Validation {
    let Some(sets) = sets else {
        return Ok(());
    };
    if sets.len() > MAX_EXPRESSION_SETS_COUNT {
        let subject = if label.is_empty() {
            "Cannot".to_owned()
        } else {
            format!("{label} cannot")
        };
        return Err(format!(
            "{subject} have more than {MAX_EXPRESSION_SETS_COUNT} rule groups"
        ));
    }
    for set in sets {
        let Some(expressions) = &set.expressions else {
            continue;
        };
        if expressions.len() > MAX_EXPRESSIONS_PER_SET {
            return Err(format!(
                "Cannot have more than {MAX_EXPRESSIONS_PER_SET} rules in a single group"
            ));
        }
        for expression in expressions {
            validate_field_name(expression.member_name.as_deref())?;
            validate_operator(expression.operator.as_deref())?;
            let is_regex = expression
                .operator
                .as_deref()
                .is_some_and(|op| op.to_ascii_lowercase().contains("regex"));
            if is_regex {
                validate_regex_pattern(expression.target_value.as_deref())?;
            } else {
                validate_string_value(expression.target_value.as_deref(), "Rule value")?;
            }
        }
    }
    Ok(())
}

/// Whether `value` holds a path-traversal sequence, ignoring ASCII case.
fn contains_path_traversal(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    PATH_TRAVERSAL_PATTERNS.iter().any(|p| lowered.contains(p))
}

// ---- The controller's checks (`SmartListController`) ----

/// `SmartListController.IsValidRegexPattern`: the length and complexity
/// guard the controller runs before it compiles a `MatchRegex` pattern. A
/// pattern that does not parse passes here; [`validate_rule_regexes`]
/// reports it.
///
/// # Errors
///
/// An empty or overlong pattern, or one too complex to try.
pub fn is_valid_regex_pattern(pattern: &str) -> Validation {
    if pattern.trim().is_empty() {
        return Err("Regex pattern cannot be null or empty".to_owned());
    }
    if utf16_len(pattern) > MAX_REGEX_PATTERN_LENGTH {
        return Err(format!(
            "Regex pattern exceeds maximum length of {MAX_REGEX_PATTERN_LENGTH} characters"
        ));
    }
    match try_compile(pattern) {
        Err(None) => {
            Err("Regex pattern is too complex and may cause performance issues".to_owned())
        }
        _ => Ok(()),
    }
}

/// The controller's regex pass over a list's rules before it saves
/// (`CreatePlaylistInternal` and the other create and update paths): each
/// `MatchRegex` rule with a pattern must pass [`is_valid_regex_pattern`]
/// and compile. The message is the `400` body.
///
/// # Errors
///
/// `Invalid regex pattern: …` for a guard failure,
/// `Invalid regex pattern '<pattern>': …` for one that does not compile.
pub fn validate_rule_regexes(sets: Option<&[ExpressionSet]>) -> Validation {
    let expressions = sets
        .unwrap_or_default()
        .iter()
        .filter_map(|set| set.expressions.as_deref())
        .flatten();
    for expression in expressions {
        if expression.operator.as_deref() != Some("MatchRegex") {
            continue;
        }
        let Some(pattern) = expression.target_value.as_deref().filter(|p| !p.is_empty()) else {
            continue;
        };
        if let Err(error) = is_valid_regex_pattern(pattern) {
            return Err(format!("Invalid regex pattern: {error}"));
        }
        if let Err(Some(message)) = try_compile(pattern) {
            tracing::debug!(
                pattern,
                "SmartLists: a rule's regex pattern does not compile"
            );
            return Err(format!("Invalid regex pattern '{pattern}': {message}"));
        }
    }
    Ok(())
}

/// The `Guid.TryParse` the controller uses, `Guid.Empty` counting as none.
fn parse_user_guid(text: &str) -> Option<Uuid> {
    ferrofin_util::guid_extensions::parse_dotnet_guid(text).filter(|id| !id.is_nil())
}

/// `SmartListController.NormalizeAndValidateUserPlaylists`: an all-users
/// playlist is expanded over `all_users` ([`expand_all_users`]); any other
/// needs at least one user, each a GUID, kept once in 32-digit form. A
/// playlist of several users is private.
///
/// # Errors
///
/// The `400` message for a playlist without valid users.
pub fn normalize_and_validate_user_playlists(
    playlist: &mut SmartPlaylistDto,
    all_users: &[Uuid],
) -> Validation {
    if playlist.all_users {
        expand_all_users(playlist, all_users);
        if playlist.user_playlists.as_ref().is_none_or(Vec::is_empty) {
            return Err(
                "At least one Jellyfin user is required for all-users playlists".to_owned(),
            );
        }
        playlist.public = false;
        return Ok(());
    }
    let Some(mappings) = playlist.user_playlists.as_ref().filter(|m| !m.is_empty()) else {
        return Err("At least one playlist user is required".to_owned());
    };
    let mut seen: Vec<Uuid> = Vec::new();
    let mut normalized = Vec::new();
    for mapping in mappings {
        let Some(id) = parse_user_guid(&mapping.user_id) else {
            return Err("All user IDs must be valid GUIDs".to_owned());
        };
        if seen.contains(&id) {
            tracing::warn!(
                user_id = %id,
                playlist = %playlist.common.name,
                "SmartLists: duplicate user in a playlist's users, skipped"
            );
            continue;
        }
        seen.push(id);
        normalized.push(UserPlaylistMapping {
            user_id: id.simple().to_string(),
            jellyfin_playlist_id: mapping.jellyfin_playlist_id.clone(),
        });
    }
    if normalized.is_empty() {
        return Err("At least one playlist user is required after removing duplicates".to_owned());
    }
    if normalized.len() > 1 {
        playlist.public = false;
    }
    playlist.user_playlists = Some(normalized);
    Ok(())
}

#[cfg(test)]
mod tests;
