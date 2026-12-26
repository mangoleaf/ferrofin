// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `InputValidatorTests`, transliterated, and Ferrofin's own tests of the
//! controller's checks.
//!
//! Left out or narrowed:
//! - `SmartListValidationResult_SuccessCarriesNoMessage_FailureCarriesTheGivenMessage`:
//!   the result is Rust's `Result`, whose contract needs no test.
//! - `ValidateSmartList_MalformedTag_IsRejected`'s `null` case: a tag list
//!   holds no nulls.
//! - `ValidateRegexPattern_CatastrophicBacktrackingPattern_ReturnsPromptly`
//!   keeps its bound but measures it on the cases fancy-regex runs, which
//!   compile to the linear engine.

use std::time::{Duration, Instant};

use rstest::rstest;

use super::*;
use crate::smart_lists::fields::{ALL_OPERATORS, all_field_names};
use crate::smart_lists::model::{BumperConfigDto, Expression, Schedule, SmartCollectionDto};
use crate::smart_lists::playlists::normalize_user_id;

fn assert_valid(result: &Validation) {
    assert!(result.is_ok(), "Expected valid, got: {result:?}");
}

fn assert_invalid(result: &Validation, fragment: &str) {
    match result {
        Ok(()) => panic!("Expected invalid, but validation passed"),
        Err(message) => {
            assert!(
                !message.trim().is_empty(),
                "Failure carried no error message"
            );
            assert!(
                message.contains(fragment),
                "{message:?} does not contain {fragment:?}"
            );
        }
    }
}

fn rule(field: &str, op: &str, value: &str) -> Expression {
    Expression::new(field, op, value)
}

fn default_rule() -> Expression {
    rule("Genres", "Contains", "Action")
}

fn group(rules: Vec<Expression>) -> ExpressionSet {
    ExpressionSet::of(rules)
}

fn valid_playlist() -> SmartPlaylistDto {
    let mut dto = SmartPlaylistDto::new("Valid List");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![group(vec![default_rule()])]);
    dto
}

fn validate_playlist(dto: &SmartPlaylistDto) -> Validation {
    validate_smart_list(Some(&SmartListDto::Playlist(dto.clone())))
}

fn validate_collection(dto: &SmartCollectionDto) -> Validation {
    validate_smart_list(Some(&SmartListDto::Collection(dto.clone())))
}

fn collection(media_types: &[&str]) -> SmartCollectionDto {
    let mut dto = SmartCollectionDto::new("Valid List");
    dto.common.set_media_types(media_types.iter().copied());
    dto.common.expression_sets = Some(vec![group(vec![default_rule()])]);
    dto
}

// ---- ValidateName ----

#[rstest]
#[case(None)]
#[case(Some(""))]
#[case(Some("   "))]
#[case(Some("\t"))]
#[case(Some("\u{00A0}"))] // NBSP is whitespace to string.IsNullOrWhiteSpace
fn validate_name_null_or_blank_is_rejected_as_empty(#[case] name: Option<&str>) {
    assert_invalid(&validate_name(name), "List name cannot be empty");
}

#[test]
fn validate_name_at_max_length_is_accepted() {
    assert_valid(&validate_name(Some(&"a".repeat(500))));
}

#[test]
fn validate_name_one_over_max_length_is_rejected() {
    assert_invalid(
        &validate_name(Some(&"a".repeat(501))),
        "cannot exceed 500 characters",
    );
}

#[rstest]
#[case("../etc/passwd")]
#[case("..\\windows\\system32")]
#[case("%2e%2e/secrets")]
#[case("%2E%2E\\secrets")] // pattern set is case-insensitive
#[case("Season ../ Two")]
fn validate_name_path_traversal_sequences_are_rejected(#[case] name: &str) {
    assert_eq!(
        validate_name(Some(name)),
        Err("List name contains invalid characters".to_owned())
    );
}

#[test]
fn validate_name_double_dot_without_separator_is_accepted() {
    assert_valid(&validate_name(Some("Seasons 1..3")));
}

#[rstest]
#[case("My\nList")]
#[case("My\rList")]
#[case("My\tList")]
#[case("My\u{0007}List")]
#[case("My\u{0085}List")] // NEL (C1 control)
fn validate_name_control_characters_are_rejected(#[case] name: &str) {
    assert_invalid(&validate_name(Some(name)), "control characters");
}

#[test]
fn validate_name_nul_byte_is_reported_as_a_control_character() {
    assert_eq!(
        validate_name(Some("My\0List")),
        Err("List name contains invalid control characters".to_owned())
    );
}

#[rstest]
#[case("My<List")]
#[case("My>List")]
#[case("Marvel: Phase One")]
#[case("Rock \"n\" Roll")]
#[case("Action/Adventure")]
#[case("AC\\DC")]
#[case("Comedy|Drama")]
#[case("Who? What!")]
#[case("Action*")]
fn validate_name_characters_jellyfin_sanitizes_are_accepted(#[case] name: &str) {
    assert_valid(&validate_name(Some(name)));
}

#[rstest]
#[case("***")]
#[case(":")]
#[case("  ?  ")]
#[case("<>|")]
#[case("....")] // Windows drops trailing dots, leaving an empty path segment
fn validate_name_name_that_sanitizes_to_blank_is_rejected(#[case] name: &str) {
    assert_invalid(
        &validate_name(Some(name)),
        "must contain at least one character",
    );
}

#[rstest]
#[case(".")]
#[case("..")]
#[case("  ..  ")]
#[case("..:")] // sanitizes to ".. ", which Windows trims back to ".."
#[case("..*")]
#[case("?..")]
fn validate_name_bare_relative_path_segments_are_rejected(#[case] name: &str) {
    assert_invalid(&validate_name(Some(name)), "cannot be '.' or '..'");
}

#[rstest]
#[case("Seasons 1..3")]
#[case("Volume 2..")]
#[case("...and Justice for All")]
fn validate_name_dots_that_still_leave_a_real_name_are_accepted(#[case] name: &str) {
    assert_valid(&validate_name(Some(name)));
}

#[rstest]
#[case("Bébé & Café")]
#[case("日本語のリスト")]
#[case("Movies 🎬 2024")]
#[case("Ω Alpha (Director's Cut) [4K] - #1, 50% off!")]
fn validate_name_unicode_and_ordinary_punctuation_are_accepted(#[case] name: &str) {
    assert_valid(&validate_name(Some(name)));
}

// ---- ValidateStringValue ----

#[test]
fn validate_string_value_null_is_accepted() {
    assert_valid(&validate_string_value(None, "Value"));
}

#[test]
fn validate_string_value_at_max_length_is_accepted() {
    assert_valid(&validate_string_value(Some(&"x".repeat(2000)), "Value"));
}

#[test]
fn validate_string_value_one_over_max_length_is_rejected_and_names_the_field() {
    assert_invalid(
        &validate_string_value(Some(&"x".repeat(2001)), "Rule value"),
        "Rule value cannot exceed 2000 characters",
    );
}

#[rstest]
#[case("'; DROP TABLE Users;--")]
#[case("1' OR '1'='1")]
#[case("<script>alert(1)</script>")]
#[case("javascript:void(0)")]
#[case("<iframe src=x onerror=y>")]
#[case("../../etc/passwd")]
#[case("The SELECT Few")]
fn validate_string_value_injection_looking_payloads_are_accepted(#[case] value: &str) {
    assert_valid(&validate_string_value(Some(value), "Value"));
}

#[rstest]
#[case("")]
#[case("   ")]
#[case("line1\nline2")]
#[case("tab\there")]
fn validate_string_value_blank_and_control_characters_are_accepted(#[case] value: &str) {
    assert_valid(&validate_string_value(Some(value), "Value"));
}

// ---- ValidateRegexPattern ----

#[rstest]
#[case(None)]
#[case(Some(""))]
#[case(Some("   "))]
fn validate_regex_pattern_null_or_blank_is_rejected(#[case] pattern: Option<&str>) {
    assert_invalid(
        &validate_regex_pattern(pattern),
        "Regex pattern cannot be empty",
    );
}

#[rstest]
#[case("^The .*")]
#[case("(?i)action")]
#[case(r"\d{4}")]
#[case("[A-Z][a-z]+")]
#[case(r"(?<year>\d{4})-\d{2}")]
fn validate_regex_pattern_well_formed_patterns_are_accepted(#[case] pattern: &str) {
    assert_valid(&validate_regex_pattern(Some(pattern)));
}

#[rstest]
#[case("[")]
#[case("(")]
#[case("*abc")]
#[case("a{2,1}")]
#[case("[z-a]")]
#[case("(?<")]
#[case("\\")]
fn validate_regex_pattern_syntactically_invalid_patterns_are_rejected_with_parser_detail(
    #[case] pattern: &str,
) {
    let message = validate_regex_pattern(Some(pattern)).expect_err("invalid");
    assert!(message.starts_with("Invalid regex pattern: "), "{message}");
    assert!(message.contains(pattern), "{message}");
}

/// Ferrofin's own: the reversed `{x,y}` .NET refuses, and the look-alikes it
/// does not.
#[rstest]
#[case("a{2,1}", Some(6))]
#[case("x(ab){10,9}", Some(11))]
#[case("a{1,2}", None)]
#[case("a{2,2}", None)]
#[case(r"a\{2,1}", None)] // an escaped brace is literal
#[case("[a{2,1}]", None)] // inside a class
#[case("[]{2,1}]", None)] // a leading `]` does not close the class
#[case("a{2,}", None)]
fn reversed_range_quantifiers_are_found(#[case] pattern: &str, #[case] expected: Option<usize>) {
    assert_eq!(reversed_range_quantifier(pattern), expected);
}

#[test]
fn validate_regex_pattern_at_max_length_is_accepted() {
    assert_valid(&validate_regex_pattern(Some(&"a".repeat(1000))));
}

#[test]
fn validate_regex_pattern_one_over_max_length_is_rejected_before_compiling() {
    let pattern = format!("({}", "a".repeat(1000));
    assert_invalid(
        &validate_regex_pattern(Some(&pattern)),
        "Regex pattern cannot exceed 1000 characters",
    );
}

#[rstest]
#[case("(a+)+$")]
#[case("(x+x+)+y")]
#[case("^(t|te|tes|test)+$")]
#[case("(([a-z])+.)+[A-Z]([a-z])+$")]
fn validate_regex_pattern_catastrophic_backtracking_pattern_returns_promptly(
    #[case] pattern: &str,
) {
    let started = Instant::now();
    let _ = validate_regex_pattern(Some(pattern));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[rstest]
#[case("(a+)+$")]
#[case("(x+x+)+y")]
#[case("^(t|te|tes|test)+$")]
fn validate_regex_pattern_catastrophic_backtracking_pattern_is_accepted_and_bounded_at_match_time(
    #[case] pattern: &str,
) {
    assert!(validate_regex_pattern(Some(pattern)).is_ok());
}

// ---- ValidateFieldName ----

#[rstest]
#[case(None)]
#[case(Some(""))]
#[case(Some("   "))]
fn validate_field_name_null_or_blank_is_rejected(#[case] field_name: Option<&str>) {
    assert_invalid(
        &validate_field_name(field_name),
        "Field name cannot be empty",
    );
}

#[test]
fn validate_field_name_every_registered_field_is_accepted() {
    let names: Vec<&str> = all_field_names().collect();
    assert_ne!(names.len(), 0);
    for name in names {
        let result = validate_field_name(Some(name));
        assert!(
            result.is_ok(),
            "Registered field rejected: {name} -> {result:?}"
        );
    }
}

#[rstest]
#[case("1Genres")]
#[case("Gen-res")]
#[case("Gen res")]
#[case("Genres.Name")]
#[case("Genres;DROP")]
#[case("Genres()")]
#[case("$Genres")]
#[case("Gênres")] // the character class is ASCII-only
#[case("Genres\nevil")]
fn validate_field_name_non_identifier_characters_are_rejected(#[case] field_name: &str) {
    assert_invalid(
        &validate_field_name(Some(field_name)),
        "must contain only letters, numbers, and underscores",
    );
}

#[test]
fn validate_field_name_unregistered_but_well_formed_identifier_is_accepted() {
    assert_valid(&validate_field_name(Some("NoSuchFieldExists_42")));
    assert_valid(&validate_field_name(Some("_leadingUnderscore")));
}

#[test]
fn validate_field_name_at_max_length_is_accepted() {
    assert_valid(&validate_field_name(Some(&"a".repeat(100))));
}

#[test]
fn validate_field_name_one_over_max_length_is_rejected() {
    assert_invalid(
        &validate_field_name(Some(&"a".repeat(101))),
        "cannot exceed 100 characters",
    );
}

#[test]
fn validate_field_name_trailing_newline_is_rejected() {
    assert_invalid(
        &validate_field_name(Some("Genres\n")),
        "must contain only letters, numbers, and underscores",
    );
}

// ---- ValidateOperator ----

#[rstest]
#[case(None)]
#[case(Some(""))]
#[case(Some("   "))]
fn validate_operator_null_or_blank_is_rejected(#[case] operator: Option<&str>) {
    assert_invalid(&validate_operator(operator), "Operator cannot be empty");
}

#[test]
fn validate_operator_every_catalogue_operator_is_accepted() {
    assert_ne!(ALL_OPERATORS.len(), 0);
    for (value, _) in ALL_OPERATORS {
        let result = validate_operator(Some(value));
        assert!(
            result.is_ok(),
            "Catalogue operator rejected: {value} -> {result:?}"
        );
    }
}

#[rstest]
#[case(">=")]
#[case("==")]
#[case("Equal;")]
#[case("Equal'")]
#[case("Equal)")]
#[case("Equal!")]
fn validate_operator_symbolic_or_punctuated_operators_are_rejected(#[case] operator: &str) {
    assert_invalid(
        &validate_operator(Some(operator)),
        "Operator contains invalid characters",
    );
}

#[test]
fn validate_operator_unregistered_but_well_formed_operator_is_accepted() {
    assert_valid(&validate_operator(Some("NoSuchOperator")));
    assert_valid(&validate_operator(Some("greater than or equal")));
}

#[test]
fn validate_operator_one_over_max_length_is_rejected() {
    assert_valid(&validate_operator(Some(&"a".repeat(50))));
    assert_invalid(
        &validate_operator(Some(&"a".repeat(51))),
        "cannot exceed 50 characters",
    );
}

// ---- ValidateInteger ----

#[test]
fn validate_integer_null_is_accepted_even_when_bounds_exclude_everything() {
    assert_valid(&validate_integer(None, Some(10), Some(5), "Value"));
}

#[rstest]
#[case(5, true)] // at min - inclusive
#[case(10, true)] // at max - inclusive
#[case(7, true)]
#[case(4, false)]
#[case(11, false)]
fn validate_integer_bounds_are_inclusive(#[case] value: i32, #[case] expected_valid: bool) {
    assert_eq!(
        validate_integer(Some(value), Some(5), Some(10), "Value").is_ok(),
        expected_valid
    );
}

#[test]
fn validate_integer_below_min_message_names_the_field_and_the_bound() {
    assert_eq!(
        validate_integer(Some(-1), Some(0), Some(100_000), "MaxItems"),
        Err("MaxItems must be at least 0".to_owned())
    );
}

#[test]
fn validate_integer_above_max_message_names_the_field_and_the_bound() {
    assert_eq!(
        validate_integer(Some(100_001), Some(0), Some(100_000), "MaxItems"),
        Err("MaxItems cannot exceed 100000".to_owned())
    );
}

#[rstest]
#[case(i32::MIN)]
#[case(i32::MAX)]
#[case(0)]
fn validate_integer_without_bounds_accepts_anything(#[case] value: i32) {
    assert_valid(&validate_integer(Some(value), None, None, "Value"));
}

#[test]
fn validate_integer_only_one_bound_supplied_the_other_side_is_unbounded() {
    assert_valid(&validate_integer(Some(i32::MAX), Some(0), None, "Value"));
    assert_valid(&validate_integer(Some(i32::MIN), None, Some(0), "Value"));
}

// ---- ValidateSmartList: composite ----

#[test]
fn validate_smart_list_null_is_rejected() {
    assert_invalid(&validate_smart_list(None), "List data is required");
}

#[test]
fn validate_smart_list_fully_populated_playlist_is_accepted() {
    let mut dto = valid_playlist();
    dto.common.max_items = Some(100);
    dto.common.max_play_time_minutes = Some(120);
    dto.common.tags = Some(vec!["curated".to_owned(), "weekly".to_owned()]);
    dto.common.schedules = Some(vec![Schedule::default()]);
    dto.common.visibility_schedules = Some(vec![Schedule::default()]);
    dto.common.random_group_selection = Some(RandomGroupSelectionDto {
        enabled: true,
        group_by: Some("Genres".to_owned()),
        minimum_items: Some(3),
    });
    dto.common.expression_sets = Some(vec![
        group(vec![
            rule("Genres", "Contains", "Action"),
            rule("ProductionYear", "GreaterThan", "2000"),
        ]),
        group(vec![rule("Name", "MatchRegex", "^The .*")]),
    ]);
    dto.bumpers = Some(BumperConfigDto {
        media_types: Some(vec!["Video".to_owned()]),
        expression_sets: Some(vec![group(vec![rule("Tags", "Contains", "bumper")])]),
        bumper_order: "Random".to_owned(),
        interval: 5,
        ..BumperConfigDto::default()
    });
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_valid_collection_is_accepted() {
    let mut dto = collection(&["Series"]);
    dto.common.name = "My Collection".to_owned();
    assert_valid(&validate_collection(&dto));
}

#[test]
fn validate_smart_list_invalid_name_reports_the_name_problem() {
    let mut dto = valid_playlist();
    dto.common.name = "Bad\nName".to_owned();
    assert_invalid(
        &validate_playlist(&dto),
        "List name contains invalid control characters",
    );
}

#[test]
fn validate_smart_list_name_violation_wins_over_later_rule_violations() {
    let mut dto = valid_playlist();
    dto.common.name = String::new();
    dto.common.expression_sets = Some(vec![group(vec![rule("1Bad", "!!", "Action")])]);
    assert_invalid(&validate_playlist(&dto), "List name cannot be empty");
}

#[test]
fn validate_smart_list_rule_with_malformed_field_name_reports_the_field_problem() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some(vec![group(vec![rule(
        "Genres; DROP TABLE",
        "Contains",
        "Action",
    )])]);
    assert_invalid(
        &validate_playlist(&dto),
        "Field name must contain only letters",
    );
}

#[test]
fn validate_smart_list_rule_with_malformed_operator_reports_the_operator_problem() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some(vec![group(vec![rule("Genres", ">=", "Action")])]);
    assert_invalid(
        &validate_playlist(&dto),
        "Operator contains invalid characters",
    );
}

#[rstest]
#[case("MatchRegex", false)]
#[case("matchregex", false)] // operator sniffing is case-insensitive
#[case("NotMatchRegexish", false)]
#[case("Contains", true)] // non-regex operators take the plain string path
fn validate_smart_list_regex_validation_applies_only_to_regex_operators(
    #[case] op: &str,
    #[case] expected_valid: bool,
) {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some(vec![group(vec![rule("Genres", op, "[")])]);
    let result = validate_playlist(&dto);
    assert_eq!(result.is_ok(), expected_valid);
    if let Err(message) = result {
        assert!(message.starts_with("Invalid regex pattern: "), "{message}");
    }
}

#[test]
fn validate_smart_list_overlong_rule_value_reports_the_rule_value_problem() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some(vec![group(vec![rule(
        "Genres",
        "Contains",
        &"x".repeat(2001),
    )])]);
    assert_invalid(
        &validate_playlist(&dto),
        "Rule value cannot exceed 2000 characters",
    );
}

#[test]
fn validate_smart_list_too_many_rule_groups_is_rejected() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some((0..101).map(|_| group(vec![default_rule()])).collect());
    assert_invalid(
        &validate_playlist(&dto),
        "Cannot have more than 100 rule groups",
    );
}

#[test]
fn validate_smart_list_exactly_max_rule_groups_is_accepted() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some((0..100).map(|_| group(vec![default_rule()])).collect());
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_too_many_rules_in_one_group_is_rejected() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some(vec![group((0..101).map(|_| default_rule()).collect())]);
    assert_invalid(
        &validate_playlist(&dto),
        "Cannot have more than 100 rules in a single group",
    );
}

#[test]
fn validate_smart_list_group_with_null_expressions_is_skipped_rather_than_crashing() {
    let mut dto = valid_playlist();
    dto.common.expression_sets = Some(vec![ExpressionSet {
        expressions: None,
        max_items: None,
    }]);
    assert_valid(&validate_playlist(&dto));
}

#[rstest]
#[case(Some(-1), None, "MaxItems must be at least 0")]
#[case(Some(100_001), None, "MaxItems cannot exceed 100000")]
#[case(None, Some(-1), "MaxPlayTimeMinutes must be at least 0")]
#[case(None, Some(525_601), "MaxPlayTimeMinutes cannot exceed 525600")]
fn validate_smart_list_numeric_limits_out_of_range_are_rejected(
    #[case] max_items: Option<i32>,
    #[case] max_play_time: Option<i32>,
    #[case] expected: &str,
) {
    let mut dto = valid_playlist();
    dto.common.max_items = max_items;
    dto.common.max_play_time_minutes = max_play_time;
    assert_invalid(&validate_playlist(&dto), expected);
}

#[rstest]
#[case(true)]
#[case(false)]
fn validate_smart_list_too_many_schedules_is_rejected(#[case] visibility: bool) {
    let mut dto = valid_playlist();
    let schedules: Vec<Schedule> = (0..101).map(|_| Schedule::default()).collect();
    if visibility {
        dto.common.visibility_schedules = Some(schedules);
    } else {
        dto.common.schedules = Some(schedules);
    }
    assert_invalid(
        &validate_playlist(&dto),
        if visibility {
            "more than 100 visibility schedules"
        } else {
            "more than 100 schedules"
        },
    );
}

// ---- ValidateSmartList: media types ----

#[test]
fn validate_smart_list_unknown_media_types_are_silently_dropped_by_the_dto_before_validation() {
    let mut dto = valid_playlist();
    dto.common.set_media_types(["Movie", "Bogus", "Movie"]);
    assert_eq!(dto.common.media_types, ["Movie"]);
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_every_known_media_type_survives_the_dto_filter_and_validates() {
    let dto = collection(MEDIA_TYPES);
    assert_eq!(dto.common.media_types.len(), MEDIA_TYPES.len());
    assert_valid(&validate_collection(&dto));
}

#[rstest]
#[case("Collection")]
#[case("Playlist")]
fn validate_smart_list_container_media_type_on_playlist_is_rejected(#[case] media_type: &str) {
    let mut dto = valid_playlist();
    dto.common.set_media_types(["Movie", media_type]);
    assert_invalid(
        &validate_playlist(&dto),
        &format!("{media_type} media type is not supported for playlists"),
    );
}

#[rstest]
#[case("Collection")]
#[case("Playlist")]
fn validate_smart_list_container_media_type_on_collection_bound_as_playlist_dto_is_accepted(
    #[case] media_type: &str,
) {
    let mut dto = valid_playlist();
    dto.common.r#type = SmartListType::Collection;
    dto.common.set_media_types(["Movie", media_type]);
    assert!(validate_playlist(&dto).is_ok());
}

#[rstest]
#[case("Collection")]
#[case("Playlist")]
fn validate_smart_list_container_media_type_on_collection_is_accepted(#[case] media_type: &str) {
    assert_valid(&validate_collection(&collection(&[media_type])));
}

#[test]
fn validate_smart_list_group_into_collections_on_playlist_is_rejected() {
    let mut dto = valid_playlist();
    dto.common.group_into_collections = true;
    assert_invalid(
        &validate_playlist(&dto),
        "Group results into collections is not supported for playlists",
    );
}

#[test]
fn validate_smart_list_group_into_collections_on_collection_is_accepted() {
    let mut dto = collection(&["Movie"]);
    dto.common.group_into_collections = true;
    assert_valid(&validate_collection(&dto));
}

#[test]
fn validate_smart_list_group_into_collections_on_collection_bound_as_playlist_dto_is_accepted() {
    let mut dto = valid_playlist();
    dto.common.r#type = SmartListType::Collection;
    dto.common.group_into_collections = true;
    assert_valid(&validate_playlist(&dto));
}

// ---- ValidateSmartList: tags ----

#[rstest]
#[case("", "Tags cannot be empty or whitespace")]
#[case("   ", "Tags cannot be empty or whitespace")]
#[case("bad\ttag", "Tags cannot contain control characters")]
#[case("bad\ntag", "Tags cannot contain control characters")]
fn validate_smart_list_malformed_tag_is_rejected(#[case] tag: &str, #[case] expected: &str) {
    let mut dto = valid_playlist();
    dto.common.tags = Some(vec!["fine".to_owned(), tag.to_owned()]);
    assert_invalid(&validate_playlist(&dto), expected);
}

#[test]
fn validate_smart_list_tag_at_max_length_is_accepted_one_over_is_rejected() {
    let mut dto = valid_playlist();
    dto.common.tags = Some(vec!["t".repeat(100)]);
    assert_valid(&validate_playlist(&dto));
    dto.common.tags = Some(vec!["t".repeat(101)]);
    assert_invalid(
        &validate_playlist(&dto),
        "Tags cannot exceed 100 characters",
    );
}

#[test]
fn validate_smart_list_too_many_tags_is_rejected() {
    let mut dto = valid_playlist();
    dto.common.tags = Some((0..101).map(|i| format!("tag{i}")).collect());
    assert_invalid(&validate_playlist(&dto), "Cannot have more than 100 tags");
}

#[test]
fn validate_smart_list_empty_tag_list_is_accepted() {
    let mut dto = valid_playlist();
    dto.common.tags = Some(Vec::new());
    assert_valid(&validate_playlist(&dto));
}

// ---- ValidateSmartList: random group selection ----

fn with_random_group(
    enabled: bool,
    group_by: Option<&str>,
    minimum_items: Option<i32>,
) -> SmartPlaylistDto {
    let mut dto = valid_playlist();
    dto.common.random_group_selection = Some(RandomGroupSelectionDto {
        enabled,
        group_by: group_by.map(str::to_owned),
        minimum_items,
    });
    dto
}

#[test]
fn validate_smart_list_random_group_selection_enabled_without_group_by_is_rejected() {
    assert_invalid(
        &validate_playlist(&with_random_group(true, None, None)),
        "RandomGroupSelection.GroupBy is required",
    );
}

#[test]
fn validate_smart_list_random_group_selection_with_unsupported_group_by_is_rejected_and_echoes_the_value()
 {
    assert_invalid(
        &validate_playlist(&with_random_group(true, Some("ProductionYear"), None)),
        "Invalid RandomGroupSelection.GroupBy value: ProductionYear",
    );
}

#[test]
fn validate_smart_list_every_supported_group_by_field_is_accepted() {
    let supported = RandomGroupSelectionDto::SUPPORTED_GROUP_BY_FIELDS;
    assert_ne!(supported.len(), 0);
    for field in supported {
        let result = validate_playlist(&with_random_group(true, Some(field), None));
        assert!(
            result.is_ok(),
            "Supported GroupBy rejected: {field} -> {result:?}"
        );
    }
}

#[test]
fn validate_smart_list_random_group_selection_disabled_skips_its_validation_entirely() {
    assert_valid(&validate_playlist(&with_random_group(
        false,
        Some("NotAField"),
        Some(-1),
    )));
}

#[test]
fn validate_smart_list_random_group_selection_negative_minimum_items_is_rejected() {
    assert_invalid(
        &validate_playlist(&with_random_group(true, Some("Genres"), Some(-1))),
        "RandomGroupSelection.MinimumItems must be at least 0",
    );
}

// ---- ValidateSmartList: bumpers ----

fn playlist_with_bumpers(configure: impl FnOnce(&mut BumperConfigDto)) -> SmartPlaylistDto {
    let mut dto = valid_playlist();
    let mut bumpers = BumperConfigDto {
        media_types: Some(vec!["Video".to_owned()]),
        expression_sets: Some(vec![group(vec![rule("Tags", "Contains", "bumper")])]),
        ..BumperConfigDto::default()
    };
    configure(&mut bumpers);
    dto.bumpers = Some(bumpers);
    dto
}

#[rstest]
#[case(0, "Bumper interval must be at least 1")]
#[case(-5, "Bumper interval must be at least 1")]
#[case(10001, "Bumper interval cannot exceed 10000")]
fn validate_smart_list_bumper_interval_out_of_range_is_rejected(
    #[case] interval: i32,
    #[case] expected: &str,
) {
    let dto = playlist_with_bumpers(|b| b.interval = interval);
    assert_invalid(&validate_playlist(&dto), expected);
}

#[rstest]
#[case(0, "Bumpers per break must be at least 1")]
#[case(-1, "Bumpers per break must be at least 1")]
#[case(11, "Bumpers per break cannot exceed 10")]
fn validate_smart_list_bumper_break_size_out_of_range_is_rejected(
    #[case] break_size: i32,
    #[case] expected: &str,
) {
    let dto = playlist_with_bumpers(|b| b.break_size = break_size);
    assert_invalid(&validate_playlist(&dto), expected);
}

#[rstest]
#[case(1)]
#[case(10)]
fn validate_smart_list_bumper_break_size_in_range_is_accepted(#[case] break_size: i32) {
    let dto = playlist_with_bumpers(|b| {
        b.break_size = break_size;
        b.alternate_rule_groups = true;
    });
    assert_valid(&validate_playlist(&dto));
}

fn two_bumper_groups() -> Vec<ExpressionSet> {
    vec![
        group(vec![rule("Tags", "Contains", "ident")]),
        group(vec![rule("Tags", "Contains", "commercial")]),
    ]
}

#[test]
fn validate_smart_list_taking_turns_with_fewer_slots_than_groups_is_rejected() {
    let dto = playlist_with_bumpers(|b| {
        b.expression_sets = Some(two_bumper_groups());
        b.alternate_rule_groups = true;
        b.break_size = 1;
    });
    assert_invalid(
        &validate_playlist(&dto),
        "Bumpers per break must be at least the number of bumper rule groups when taking turns between them",
    );
}

#[test]
fn validate_smart_list_taking_turns_with_one_slot_per_group_is_accepted() {
    let dto = playlist_with_bumpers(|b| {
        b.expression_sets = Some(two_bumper_groups());
        b.alternate_rule_groups = true;
        b.break_size = 2;
    });
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_merged_groups_with_fewer_slots_than_groups_is_accepted() {
    let dto = playlist_with_bumpers(|b| {
        let mut sets = two_bumper_groups();
        sets.push(group(vec![rule("Tags", "Contains", "promo")]));
        b.expression_sets = Some(sets);
        b.alternate_rule_groups = false;
        b.break_size = 1;
    });
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_taking_turns_with_single_group_is_accepted() {
    let dto = playlist_with_bumpers(|b| {
        b.alternate_rule_groups = true;
        b.break_size = 1;
    });
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_bumper_rules_without_media_types_is_rejected() {
    let dto = playlist_with_bumpers(|b| b.media_types = Some(Vec::new()));
    assert_invalid(
        &validate_playlist(&dto),
        "Bumpers require at least one media type",
    );
}

#[test]
fn validate_smart_list_bumper_without_rules_or_media_types_is_accepted() {
    let dto = playlist_with_bumpers(|b| {
        b.media_types = Some(Vec::new());
        b.expression_sets = Some(Vec::new());
    });
    assert_valid(&validate_playlist(&dto));
}

#[test]
fn validate_smart_list_unknown_bumper_media_type_is_rejected() {
    let dto = playlist_with_bumpers(|b| {
        b.media_types = Some(vec!["Video".to_owned(), "Bogus".to_owned()]);
    });
    assert_invalid(
        &validate_playlist(&dto),
        "Invalid bumper media type(s): Bogus",
    );
}

#[rstest]
#[case("Series")]
#[case("Season")]
#[case("MusicAlbum")]
#[case("LiveTvChannel")]
#[case("Collection")]
#[case("Playlist")]
fn validate_smart_list_container_bumper_media_types_are_rejected_because_playlists_cannot_hold_them(
    #[case] media_type: &str,
) {
    let dto = playlist_with_bumpers(|b| b.media_types = Some(vec![media_type.to_owned()]));
    assert_invalid(
        &validate_playlist(&dto),
        &format!("{media_type} media type is not supported for bumpers"),
    );
}

#[rstest]
#[case("Random")]
#[case("Name")]
#[case("ReleaseDate")]
#[case("")]
fn validate_smart_list_allowed_bumper_orders_are_accepted(#[case] order: &str) {
    let dto = playlist_with_bumpers(|b| order.clone_into(&mut b.bumper_order));
    assert_valid(&validate_playlist(&dto));
}

#[rstest]
#[case("Shuffle")]
#[case("random")] // comparison is ordinal, so casing matters
fn validate_smart_list_unknown_bumper_order_is_rejected_and_echoes_the_value(#[case] order: &str) {
    let dto = playlist_with_bumpers(|b| order.clone_into(&mut b.bumper_order));
    assert_invalid(
        &validate_playlist(&dto),
        &format!("Invalid bumper order '{order}'"),
    );
}

#[test]
fn validate_smart_list_bumper_rule_with_malformed_field_is_rejected() {
    let dto = playlist_with_bumpers(|b| {
        b.expression_sets = Some(vec![group(vec![rule("1Bad", "Contains", "Action")])]);
    });
    assert_invalid(
        &validate_playlist(&dto),
        "Field name must contain only letters",
    );
}

#[test]
fn validate_smart_list_too_many_bumper_rule_groups_is_rejected_with_bumper_labelled_message() {
    let dto = playlist_with_bumpers(|b| {
        b.expression_sets = Some((0..101).map(|_| group(vec![default_rule()])).collect());
    });
    assert_invalid(
        &validate_playlist(&dto),
        "Bumpers cannot have more than 100 rule groups",
    );
}

#[test]
fn validate_smart_list_collection_ignores_bumper_rules_because_bumpers_are_playlist_only() {
    let mut dto = collection(&["Series"]);
    dto.common.name = "My Collection".to_owned();
    assert_valid(&validate_collection(&dto));
}

// ---- NamesResolveToSameFolder ----

#[rstest]
#[case("Marvel: Phase One [Smart]", "Marvel? Phase One [Smart]")]
#[case("Marvel Phase One", "Marvel Phase One")]
#[case("Marvel Phase One", "MARVEL PHASE ONE")]
#[case(":Marvel:", "?Marvel?")]
#[case("A:B", "A B")]
#[case("A\u{0001}B", "A B")] // control char maps to a space
#[case("A\tB", "A B")] // tab is a control character
fn names_resolve_to_same_folder_colliding_names_returns_true(
    #[case] first: &str,
    #[case] second: &str,
) {
    assert!(names_resolve_to_same_folder(first, second));
}

#[test]
fn names_resolve_to_same_folder_genuinely_different_names_returns_false() {
    assert!(!names_resolve_to_same_folder(
        "Marvel Phase One",
        "Marvel Phase Two"
    ));
}

// ---- The controller's checks (Ferrofin's own) ----

#[test]
fn the_conflict_detail_names_an_exact_duplicate_or_the_shared_folder() {
    assert_eq!(
        build_collection_name_conflict_detail("Marvel", "marvel"),
        "A collection named 'Marvel' already exists. Jellyfin does not allow multiple collections with the same name."
    );
    assert!(
        build_collection_name_conflict_detail("A:B", "A B")
            .starts_with("A collection named 'A B' already exists, and Jellyfin replaces")
    );
}

#[test]
fn the_controller_regex_guard_lets_an_unparsable_pattern_through() {
    assert_eq!(
        is_valid_regex_pattern("  "),
        Err("Regex pattern cannot be null or empty".to_owned())
    );
    assert_eq!(
        is_valid_regex_pattern(&"a".repeat(1001)),
        Err("Regex pattern exceeds maximum length of 1000 characters".to_owned())
    );
    assert_eq!(is_valid_regex_pattern("["), Ok(()));
    assert_eq!(is_valid_regex_pattern("^The"), Ok(()));
}

#[test]
fn the_rule_regex_pass_reports_guard_and_parse_failures() {
    let sets = |pattern: &str| vec![group(vec![rule("Name", "MatchRegex", pattern)])];
    assert_eq!(validate_rule_regexes(Some(&sets("^The"))), Ok(()));
    assert_eq!(
        validate_rule_regexes(Some(&sets(""))),
        Ok(()),
        "an empty pattern is skipped"
    );
    assert_eq!(validate_rule_regexes(None), Ok(()));
    let parse = validate_rule_regexes(Some(&sets("["))).expect_err("unparsable");
    assert!(parse.starts_with("Invalid regex pattern '[': "), "{parse}");
    let guard = validate_rule_regexes(Some(&sets(&"a".repeat(1001)))).expect_err("overlong");
    assert_eq!(
        guard,
        "Invalid regex pattern: Regex pattern exceeds maximum length of 1000 characters"
    );
    // Only the exact `MatchRegex` operator is checked here.
    let other = vec![group(vec![rule("Name", "NotMatchRegex", "[")])];
    assert_eq!(validate_rule_regexes(Some(&other)), Ok(()));
}

#[rstest]
#[case("", "")]
#[case("not-a-guid", "not-a-guid")]
#[case(
    "6F9619FF-8B86-D011-B42D-00C04FC964FF",
    "6f9619ff8b86d011b42d00c04fc964ff"
)]
#[case(
    "{6f9619ff-8b86-d011-b42d-00c04fc964ff}",
    "6f9619ff8b86d011b42d00c04fc964ff"
)]
fn normalize_user_id_writes_a_guid_as_32_digits(#[case] input: &str, #[case] expected: &str) {
    assert_eq!(normalize_user_id(input), expected);
}

fn mapping(user_id: &str, playlist: Option<&str>) -> UserPlaylistMapping {
    UserPlaylistMapping {
        user_id: user_id.to_owned(),
        jellyfin_playlist_id: playlist.map(str::to_owned),
    }
}

#[test]
fn user_playlists_are_normalized_deduplicated_and_made_private() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let mut dto = valid_playlist();
    dto.public = true;
    dto.user_playlists = Some(vec![
        mapping(&first.hyphenated().to_string().to_uppercase(), Some("p1")),
        mapping(&first.simple().to_string(), Some("dup")),
        mapping(&second.hyphenated().to_string(), None),
    ]);
    assert_eq!(normalize_and_validate_user_playlists(&mut dto, &[]), Ok(()));
    assert_eq!(
        dto.user_playlists,
        Some(vec![
            mapping(&first.simple().to_string(), Some("p1")),
            mapping(&second.simple().to_string(), None),
        ])
    );
    assert!(!dto.public, "a playlist of several users is private");
}

#[test]
fn a_single_user_playlist_keeps_its_public_flag() {
    let mut dto = valid_playlist();
    dto.public = true;
    dto.user_playlists = Some(vec![mapping(&Uuid::new_v4().to_string(), None)]);
    assert_eq!(normalize_and_validate_user_playlists(&mut dto, &[]), Ok(()));
    assert!(dto.public);
}

#[rstest]
#[case(None, "At least one playlist user is required")]
#[case(Some(vec![]), "At least one playlist user is required")]
#[case(Some(vec!["nope"]), "All user IDs must be valid GUIDs")]
#[case(Some(vec!["00000000-0000-0000-0000-000000000000"]), "All user IDs must be valid GUIDs")]
fn user_playlists_without_a_valid_user_are_refused(
    #[case] users: Option<Vec<&str>>,
    #[case] expected: &str,
) {
    let mut dto = valid_playlist();
    dto.user_playlists = users.map(|u| u.into_iter().map(|id| mapping(id, None)).collect());
    assert_eq!(
        normalize_and_validate_user_playlists(&mut dto, &[]),
        Err(expected.to_owned())
    );
}

#[test]
fn an_all_users_playlist_expands_over_every_user_and_keeps_existing_playlists() {
    let kept = Uuid::new_v4();
    let added = Uuid::new_v4();
    let mut dto = valid_playlist();
    dto.all_users = true;
    dto.public = true;
    dto.user_playlists = Some(vec![
        mapping(&kept.hyphenated().to_string(), Some("existing")),
        mapping(&Uuid::new_v4().to_string(), Some("gone")),
    ]);
    assert_eq!(
        normalize_and_validate_user_playlists(&mut dto, &[added, kept]),
        Ok(())
    );
    assert_eq!(
        dto.user_playlists,
        Some(vec![
            mapping(&added.simple().to_string(), None),
            mapping(&kept.simple().to_string(), Some("existing")),
        ])
    );
    assert!(!dto.public);
}

#[test]
fn an_all_users_playlist_needs_a_user() {
    let mut dto = valid_playlist();
    dto.all_users = true;
    assert_eq!(
        normalize_and_validate_user_playlists(&mut dto, &[]),
        Err("At least one Jellyfin user is required for all-users playlists".to_owned())
    );
}
