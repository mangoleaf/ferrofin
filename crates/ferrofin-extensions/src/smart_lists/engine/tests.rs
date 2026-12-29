// SPDX-License-Identifier: AGPL-3.0-only
//
// Transliterated from jellyfin-smartlists-plugin v12.3.1.0
// (`Jellyfin.Plugin.SmartLists.Tests/Core/QueryEngine/EngineOperatorTests.cs` and
// `EngineInternalsTests.cs`), Copyright (c) jyourstone and the SmartLists contributors,
// AGPL-3.0. Upstream's null list elements have no Rust form: a list here holds strings,
// so those cases test the list without them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{TimeZone, Utc};
use rstest::rstest;

use super::*;

const USER_ID_DASHED: &str = "3fa85f64-5717-4562-b3fc-2c963f66afa6";
const USER_ID_N: &str = "3fa85f6457174562b3fc2c963f66afa6";

fn affixes() -> Arc<NameAffixes> {
    Arc::new(NameAffixes::default())
}

fn compile_with(rule: &Expression, default_user_id: &str) -> CompiledRule {
    compile_rule(rule, default_user_id, &affixes()).expect("the rule compiles")
}

fn compile(field: &str, op: &str, target: &str) -> CompiledRule {
    compile_with(&Expression::new(field, op, target), "")
}

fn rejected_with(rule: &Expression, default_user_id: &str) -> EngineError {
    compile_rule(rule, default_user_id, &affixes()).expect_err("the rule does not compile")
}

fn rejected(field: &str, op: &str, target: &str) -> EngineError {
    rejected_with(&Expression::new(field, op, target), "")
}

fn eval(rule: &CompiledRule, operand: &Operand) -> bool {
    rule.matches(operand).expect("the rule evaluates")
}

fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let seconds = Utc
        .with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .expect("a real time")
        .timestamp() as f64;
    seconds
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

fn item() -> Operand {
    Operand::new("item")
}

fn with_tags(tags: &[&str]) -> Operand {
    Operand {
        tags: strings(tags),
        ..item()
    }
}

fn user_rule(field: &str, op: &str, target: &str) -> Expression {
    Expression {
        user_id: Some(USER_ID_DASHED.to_owned()),
        ..Expression::new(field, op, target)
    }
}

// ----- EngineOperatorTests -----

#[rstest]
#[case("The Matrix", "The Matrix", true)]
#[case("The Matrix", "the matrix", true)]
#[case("The Matrix", "THE MATRIX", true)]
#[case("The Matrix", "Matrix", false)]
#[case("The Matrix", "", false)]
#[case("", "", true)]
fn string_equal_is_case_insensitive_whole_value_match(
    #[case] name: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "Equal", target), &Operand::new(name)),
        expected
    );
}

#[rstest]
#[case("The Matrix", "the matrix", false)]
#[case("The Matrix", "Matrix", true)]
#[case("", "Matrix", true)]
#[case("", "", false)]
fn string_not_equal_is_negation_of_equal(
    #[case] name: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "NotEqual", target), &Operand::new(name)),
        expected
    );
}

#[rstest]
#[case("The Matrix", "matr", true)]
#[case("The Matrix", "MATRIX", true)]
#[case("The Matrix", "Reloaded", false)]
#[case("The Matrix", "", true)]
#[case("", "", true)]
#[case("", "Matrix", false)]
fn string_contains_is_case_insensitive_substring(
    #[case] name: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "Contains", target), &Operand::new(name)),
        expected
    );
}

#[rstest]
#[case("The Matrix", "matr", false)]
#[case("The Matrix", "Reloaded", true)]
#[case("", "Matrix", true)]
fn string_not_contains_is_negation_of_contains(
    #[case] name: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "NotContains", target), &Operand::new(name)),
        expected
    );
}

#[rstest]
#[case("The Matrix", "Matrix;Inception", true)]
#[case("The Matrix", "matr", true)]
#[case("The Matrix", "  Inception ; the matrix  ", true)]
#[case("The Matrix", "Inception;Avatar", false)]
#[case("The Matrix", "", false)]
#[case("The Matrix", ";;", false)]
#[case("", "Matrix", false)]
fn string_is_in_is_substring_match_against_semicolon_list(
    #[case] name: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "IsIn", target), &Operand::new(name)),
        expected
    );
}

#[rstest]
#[case("The Matrix", "Matrix;Inception", false)]
#[case("The Matrix", "Avatar", true)]
#[case("", "Matrix", true)]
#[case("The Matrix", "", true)]
fn string_is_not_in_is_true_when_either_side_is_empty(
    #[case] name: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "IsNotIn", target), &Operand::new(name)),
        expected
    );
}

#[rstest]
#[case("The Matrix", "^The", true)]
#[case("The Matrix", "^the", false)]
#[case("The Matrix", "Matr.x$", true)]
#[case("The Matrix", "^Matrix", false)]
fn string_match_regex_is_case_sensitive(
    #[case] name: &str,
    #[case] pattern: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Name", "MatchRegex", pattern), &Operand::new(name)),
        expected
    );
}

/// A `{x,y}` with x > y is refused as .NET refuses it, not read as text.
#[test]
fn a_reversed_range_quantifier_is_refused_with_the_dotnet_message() {
    let EngineError::Invalid(message) = rejected("Name", "MatchRegex", "a{3,1}") else {
        panic!("not refused");
    };
    assert_eq!(
        message,
        "Invalid regex pattern 'a{3,1}': Invalid pattern 'a{3,1}' at offset 6. Illegal {x,y} with x > y."
    );
}

#[test]
fn string_match_regex_invalid_pattern_throws_at_compile_time() {
    assert!(matches!(
        rejected("Name", "MatchRegex", "[unclosed"),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case("ItemType", "Contains")]
#[case("ItemType", "MatchRegex")]
#[case("Name", "GreaterThan")]
#[case("Name", "After")]
fn string_field_rejects_operator_outside_field_whitelist(#[case] field: &str, #[case] op: &str) {
    assert!(matches!(
        rejected(field, op, "anything"),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case(&["Action", "Sci-Fi"], "action", true)]
#[case(&["Action", "Sci-Fi"], "Sci-Fi", true)]
#[case(&["Action"], "Act", false)]
#[case(&[], "Action", false)]
#[case(&[], "", false)]
fn list_equal_matches_any_element_whole_value(
    #[case] tags: &[&str],
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "Equal", target), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action"], "action", false)]
#[case(&["Action", "Drama"], "Drama", false)]
#[case(&["Action"], "Drama", true)]
#[case(&[], "Action", true)]
fn list_not_equal_is_true_for_empty_list(
    #[case] tags: &[&str],
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "NotEqual", target), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action", "Sci-Fi"], "sci", true)]
#[case(&["Action"], "ion", true)]
#[case(&["Action"], "drama", false)]
#[case(&["Action"], "", true)]
#[case(&[], "", false)]
#[case(&[], "action", false)]
fn list_contains_matches_substring_of_any_element(
    #[case] tags: &[&str],
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "Contains", target), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action"], "ion", false)]
#[case(&["Action"], "drama", true)]
#[case(&[], "action", true)]
fn list_not_contains_is_true_for_empty_list(
    #[case] tags: &[&str],
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "NotContains", target), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action", "Sci-Fi"], "Drama;sci", true)]
#[case(&["Action"], "act", true)]
#[case(&["Action"], "Drama;Comedy", false)]
#[case(&["Action"], "", false)]
#[case(&[], "Action", false)]
fn list_is_in_matches_any_element_against_semicolon_list(
    #[case] tags: &[&str],
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "IsIn", target), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action"], "Drama;action", false)]
#[case(&["Action"], "Drama", true)]
#[case(&[], "Action", true)]
fn list_is_not_in_is_true_for_empty_list(
    #[case] tags: &[&str],
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "IsNotIn", target), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action"], "^Act", true)]
#[case(&["Action"], "^act", false)]
#[case(&["Action", "Sci-Fi"], "Fi$", true)]
#[case(&[], "^$", true)]
#[case(&[], "^Act", false)]
fn list_match_regex_is_case_sensitive_and_empty_list_tests_empty_string(
    #[case] tags: &[&str],
    #[case] pattern: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        eval(&compile("Tags", "MatchRegex", pattern), &with_tags(tags)),
        expected
    );
}

#[rstest]
#[case(&["Action", "Drama"], "Action", true)]
#[case(&["Action", "Drama"], "drama", true)]
#[case(&["Action"], "Act", false)]
#[case(&[], "Action", false)]
fn any_item_equals_matches_when_any_element_equals(
    #[case] list: &[&str],
    #[case] value: &str,
    #[case] expected: bool,
) {
    assert_eq!(any_item_equals(&strings(list), Some(value)), expected);
}

#[rstest]
#[case(&["Action"], "Action", true)]
#[case(&["action"], "Action", true)]
#[case(&["", "Action"], "Action", true)]
#[case(&["Action", "Drama"], "Action", false)]
#[case(&["Action", "Action"], "Action", false)]
#[case(&["Action"], "Drama", false)]
#[case(&[], "Action", false)]
fn only_item_equals_requires_exactly_one_non_empty_element(
    #[case] list: &[&str],
    #[case] value: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        only_item_equals(&strings(list), Some(value), None),
        expected
    );
}

#[test]
fn any_collection_equals_strips_configured_suffix_where_any_item_equals_does_not() {
    let collections = strings(&["Marvel [Smart]"]);
    let affixes = NameAffixes::default();
    assert!(any_container_equals(&collections, Some("Marvel"), &affixes));
    assert!(!any_item_equals(&collections, Some("Marvel")));
    assert!(any_container_equals(
        &collections,
        Some("Marvel [Smart]"),
        &affixes
    ));
    assert!(!any_container_equals(&collections, Some("DC"), &affixes));
}

#[test]
fn only_collection_equals_strips_suffix_but_still_requires_a_single_entry() {
    let affixes = NameAffixes::default();
    assert!(only_item_equals(
        &strings(&["Marvel [Smart]"]),
        Some("Marvel"),
        Some(&affixes)
    ));
    assert!(!only_item_equals(
        &strings(&["Marvel [Smart]", "DC [Smart]"]),
        Some("Marvel"),
        Some(&affixes)
    ));
}

#[test]
fn collections_equal_matches_base_name_of_suffixed_collection() {
    let operand = Operand {
        collections: strings(&["Marvel [Smart]"]),
        ..item()
    };
    assert!(eval(&compile("Collections", "Equal", "Marvel"), &operand));
    assert!(!eval(&compile("Collections", "Equal", "DC"), &operand));
    assert!(!eval(
        &compile("Collections", "NotEqual", "Marvel"),
        &operand
    ));
}

#[test]
fn collections_equal_strips_the_configured_affixes() {
    let operand = Operand {
        collections: strings(&["Pre Marvel"]),
        ..item()
    };
    let rule = compile_rule(
        &Expression::new("Collections", "Equal", "Marvel"),
        "",
        &Arc::new(NameAffixes::new("Pre", "")),
    )
    .expect("compiles");
    assert!(eval(&rule, &operand));
}

#[rstest]
#[case("Equal", 2000, true)]
#[case("Equal", 2001, false)]
#[case("NotEqual", 2000, false)]
#[case("NotEqual", 1999, true)]
#[case("GreaterThan", 1999, false)]
#[case("GreaterThan", 2000, false)]
#[case("GreaterThan", 2001, true)]
#[case("GreaterThanOrEqual", 1999, false)]
#[case("GreaterThanOrEqual", 2000, true)]
#[case("LessThan", 2000, false)]
#[case("LessThan", 1999, true)]
#[case("LessThanOrEqual", 2000, true)]
#[case("LessThanOrEqual", 2001, false)]
fn numeric_comparison_honours_exact_boundary(
    #[case] op: &str,
    #[case] production_year: i32,
    #[case] expected: bool,
) {
    let rule = compile("ProductionYear", op, "2000");
    let operand = Operand {
        production_year,
        ..item()
    };
    assert_eq!(eval(&rule, &operand), expected);
}

#[test]
fn numeric_default_zero_satisfies_less_than_comparisons() {
    let operand = item();
    assert_eq!(operand.production_year, 0);
    assert!(eval(
        &compile("ProductionYear", "LessThan", "2000"),
        &operand
    ));
    assert!(!eval(
        &compile("ProductionYear", "GreaterThan", "0"),
        &operand
    ));
}

#[test]
fn float_field_parses_target_with_invariant_culture() {
    let operand = Operand {
        community_rating: 8.5,
        ..item()
    };
    assert!(eval(&compile("CommunityRating", "Equal", "8.5"), &operand));
    assert!(eval(
        &compile("CommunityRating", "GreaterThan", "8.4"),
        &operand
    ));
    assert!(!eval(
        &compile("CommunityRating", "GreaterThan", "8.5"),
        &operand
    ));
}

#[rstest]
#[case("Contains")]
#[case("IsIn")]
#[case("MatchRegex")]
fn numeric_field_rejects_non_comparison_operator(#[case] op: &str) {
    assert!(matches!(
        rejected("ProductionYear", op, "2000"),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case(90.0, true)]
#[case(89.6, true)]
#[case(90.4, true)]
#[case(89.4, false)]
#[case(90.6, false)]
fn runtime_minutes_in_seconds_equal_uses_half_second_window(
    #[case] actual_seconds: f64,
    #[case] expected: bool,
) {
    let rule = compile_with(
        &Expression {
            runtime_unit: Some("seconds".to_owned()),
            ..Expression::new("RuntimeMinutes", "Equal", "90")
        },
        "",
    );
    let operand = Operand {
        runtime_minutes: actual_seconds / 60.0,
        ..item()
    };
    assert_eq!(eval(&rule, &operand), expected);
}

#[test]
fn runtime_minutes_in_seconds_converts_target_to_minutes_for_ordering_operators() {
    let rule = compile_with(
        &Expression {
            runtime_unit: Some("seconds".to_owned()),
            ..Expression::new("RuntimeMinutes", "GreaterThan", "90")
        },
        "",
    );
    let at = |seconds: f64| Operand {
        runtime_minutes: seconds / 60.0,
        ..item()
    };
    assert!(eval(&rule, &at(91.0)));
    assert!(!eval(&rule, &at(90.0)));
}

fn created(date_created: f64) -> Operand {
    Operand {
        date_created,
        ..item()
    }
}

#[test]
fn date_equal_matches_any_time_within_target_utc_day() {
    let rule = compile("DateCreated", "Equal", "2024-01-15");
    assert!(eval(&rule, &created(utc(2024, 1, 15, 0, 0, 0))));
    assert!(eval(&rule, &created(utc(2024, 1, 15, 23, 59, 59))));
    assert!(!eval(&rule, &created(utc(2024, 1, 16, 0, 0, 0))));
    assert!(!eval(&rule, &created(utc(2024, 1, 14, 23, 59, 59))));
}

#[test]
fn date_not_equal_matches_only_outside_target_utc_day() {
    let rule = compile("DateCreated", "NotEqual", "2024-01-15");
    assert!(!eval(&rule, &created(utc(2024, 1, 15, 12, 0, 0))));
    assert!(eval(&rule, &created(utc(2024, 1, 16, 0, 0, 0))));
    assert!(eval(&rule, &created(utc(2024, 1, 14, 23, 59, 59))));
}

#[test]
fn date_after_and_before_are_strict_at_midnight_boundary() {
    let after = compile("DateCreated", "After", "2024-01-15");
    let before = compile("DateCreated", "Before", "2024-01-15");
    let midnight = created(utc(2024, 1, 15, 0, 0, 0));
    assert!(!eval(&after, &midnight));
    assert!(!eval(&before, &midnight));
    assert!(eval(&after, &created(utc(2024, 1, 15, 0, 0, 1))));
    assert!(eval(&before, &created(utc(2024, 1, 14, 23, 59, 59))));
}

#[rstest]
#[case("1", true)]
#[case("0", false)]
#[case("2", false)]
fn date_weekday_matches_utc_day_of_week(#[case] target: &str, #[case] expected: bool) {
    let rule = compile("DateCreated", "Weekday", target);
    assert_eq!(eval(&rule, &created(utc(2024, 1, 15, 12, 0, 0))), expected);
}

#[rstest]
#[case("7")]
#[case("-1")]
#[case("Monday")]
fn date_weekday_rejects_out_of_range_or_non_numeric_target(#[case] target: &str) {
    assert!(matches!(
        rejected("DateCreated", "Weekday", target),
        EngineError::Invalid(_)
    ));
}

#[test]
fn date_new_than_and_older_than_split_at_the_relative_cutoff() {
    #[allow(clippy::cast_precision_loss)]
    let now = Utc::now().timestamp() as f64;
    let newer_than_a_week = compile("DateCreated", "NewerThan", "7:days");
    let older_than_a_week = compile("DateCreated", "OlderThan", "7:days");
    let recent = created(now - 60.0 * 60.0 * 24.0);
    let ancient = created(now - 60.0 * 60.0 * 24.0 * 30.0);
    assert!(eval(&newer_than_a_week, &recent));
    assert!(!eval(&newer_than_a_week, &ancient));
    assert!(!eval(&older_than_a_week, &recent));
    assert!(eval(&older_than_a_week, &ancient));
}

#[rstest]
#[case("7 days")]
#[case("7:fortnights")]
#[case("-7:days")]
#[case("days:7")]
fn relative_date_rejects_malformed_target(#[case] target: &str) {
    assert!(matches!(
        rejected("DateCreated", "NewerThan", target),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case("2024-1-15")]
#[case("15/01/2024")]
#[case("not-a-date")]
fn date_field_rejects_non_iso_target(#[case] target: &str) {
    assert!(matches!(
        rejected("DateCreated", "After", target),
        EngineError::Invalid(_)
    ));
}

fn with_unknown_dates(field: &str, op: &str, target: &str) -> Expression {
    Expression {
        include_unknown_dates: Some(true),
        ..Expression::new(field, op, target)
    }
}

#[test]
fn release_date_unknown_is_excluded_unless_include_unknown_dates_is_set() {
    let unknown = Operand {
        release_date: 0.0,
        date_created: 0.0,
        ..item()
    };
    assert!(!eval(
        &compile("ReleaseDate", "Before", "2024-01-15"),
        &unknown
    ));
    assert!(!eval(
        &compile("ReleaseDate", "After", "2024-01-15"),
        &unknown
    ));
    let including = compile_with(
        &with_unknown_dates("ReleaseDate", "Before", "2024-01-15"),
        "",
    );
    let including_after = compile_with(
        &with_unknown_dates("ReleaseDate", "After", "2024-01-15"),
        "",
    );
    assert!(eval(&including, &unknown));
    assert!(eval(&including_after, &unknown));
    assert!(eval(
        &compile("DateCreated", "Before", "2024-01-15"),
        &unknown
    ));
}

#[test]
fn release_date_known_ignores_include_unknown_dates() {
    let known = Operand {
        release_date: utc(2020, 6, 1, 0, 0, 0),
        ..item()
    };
    let rule = compile_with(
        &with_unknown_dates("ReleaseDate", "Before", "2024-01-15"),
        "",
    );
    assert!(eval(&rule, &known));
    assert!(!eval(
        &compile_with(
            &with_unknown_dates("ReleaseDate", "After", "2024-01-15"),
            ""
        ),
        &known
    ));
}

#[rstest]
#[case(Some(true), "Equal", "true", true)]
#[case(Some(true), "Equal", "false", false)]
#[case(Some(true), "NotEqual", "true", false)]
#[case(Some(false), "Equal", "false", true)]
#[case(None, "Equal", "false", true)]
#[case(None, "Equal", "true", false)]
fn is_favorite_resolves_per_user_with_false_default(
    #[case] stored: Option<bool>,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let mut operand = item();
    if let Some(stored) = stored {
        operand
            .is_favorite_by_user
            .insert(USER_ID_N.to_owned(), stored);
    }
    let rule = compile_with(&user_rule("IsFavorite", op, target), "");
    assert_eq!(eval(&rule, &operand), expected);
}

#[test]
fn user_specific_field_normalizes_dashed_user_id_to_n_format() {
    let mut operand = item();
    operand
        .is_favorite_by_user
        .insert(USER_ID_N.to_owned(), true);
    assert!(eval(
        &compile_with(&user_rule("IsFavorite", "Equal", "true"), ""),
        &operand
    ));
    let n_form = Expression {
        user_id: Some(USER_ID_N.to_owned()),
        ..Expression::new("IsFavorite", "Equal", "true")
    };
    assert!(eval(&compile_with(&n_form, ""), &operand));
}

#[test]
fn user_specific_field_without_user_id_falls_back_to_default_user_id() {
    let mut operand = item();
    operand
        .is_favorite_by_user
        .insert(USER_ID_N.to_owned(), true);
    let rule = compile_with(
        &Expression::new("IsFavorite", "Equal", "true"),
        USER_ID_DASHED,
    );
    assert!(eval(&rule, &operand));
}

#[test]
fn user_specific_field_with_no_user_id_anywhere_throws() {
    assert!(matches!(
        rejected_with(&Expression::new("IsFavorite", "Equal", "true"), ""),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case(true, "Equal", "true", true)]
#[case(false, "Equal", "true", false)]
#[case(false, "Equal", "false", true)]
#[case(true, "NotEqual", "true", false)]
#[case(false, "NotEqual", "true", true)]
fn is_3d_matches_plain_boolean(
    #[case] is_3d: bool,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let operand = Operand { is_3d, ..item() };
    assert_eq!(eval(&compile("Is3D", op, target), &operand), expected);
}

#[rstest]
#[case("true", true)]
#[case(" TRUE ", true)]
#[case("\"true\"", true)]
#[case("'true'", true)]
fn boolean_target_tolerant_of_whitespace_and_quotes(#[case] target: &str, #[case] expected: bool) {
    let mut operand = item();
    operand
        .is_favorite_by_user
        .insert(USER_ID_N.to_owned(), true);
    let rule = compile_with(&user_rule("IsFavorite", "Equal", target), "");
    assert_eq!(eval(&rule, &operand), expected);
}

#[rstest]
#[case("yes")]
#[case("1")]
#[case("")]
fn boolean_field_rejects_non_boolean_target(#[case] target: &str) {
    assert!(matches!(
        rejected_with(&user_rule("IsFavorite", "Equal", target), ""),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case("GreaterThan")]
#[case("Contains")]
fn boolean_field_rejects_non_equality_operator(#[case] op: &str) {
    assert!(matches!(
        rejected_with(&user_rule("IsFavorite", op, "true"), ""),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case(Some("Played"), "Played", true)]
#[case(Some("Played"), "played", true)]
#[case(Some("Played"), "Unplayed", false)]
#[case(None, "Unplayed", true)]
#[case(None, "Played", false)]
fn playback_status_defaults_to_unplayed_and_ignores_case(
    #[case] stored: Option<&str>,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let mut operand = item();
    if let Some(stored) = stored {
        operand
            .playback_status_by_user
            .insert(USER_ID_N.to_owned(), stored.to_owned());
    }
    let rule = compile_with(&user_rule("PlaybackStatus", "Equal", target), "");
    assert_eq!(eval(&rule, &operand), expected);
}

#[rstest]
#[case("true", "Played", true)]
#[case("true", "Unplayed", false)]
#[case("false", "Unplayed", true)]
#[case("\"false\"", "Unplayed", true)]
fn legacy_is_played_translates_boolean_target_to_playback_status(
    #[case] target: &str,
    #[case] stored: &str,
    #[case] expected: bool,
) {
    let mut operand = item();
    operand
        .playback_status_by_user
        .insert(USER_ID_N.to_owned(), stored.to_owned());
    let rule = compile_with(&user_rule("IsPlayed", "Equal", target), "");
    assert_eq!(eval(&rule, &operand), expected);
}

#[rstest]
#[case(Some(5), "GreaterThan", "4", true)]
#[case(Some(5), "GreaterThan", "5", false)]
#[case(Some(5), "GreaterThanOrEqual", "5", true)]
#[case(Some(5), "Equal", "5", true)]
#[case(None, "Equal", "0", true)]
#[case(None, "GreaterThan", "0", false)]
fn play_count_resolves_per_user_with_zero_default(
    #[case] stored: Option<i32>,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let mut operand = item();
    if let Some(stored) = stored {
        operand
            .play_count_by_user
            .insert(USER_ID_N.to_owned(), stored);
    }
    let rule = compile_with(&user_rule("PlayCount", op, target), "");
    assert_eq!(eval(&rule, &operand), expected);
}

#[rstest]
#[case(Some(10.0), "GreaterThan", "8", true)]
#[case(Some(8.0), "GreaterThan", "8", false)]
#[case(Some(8.0), "GreaterThanOrEqual", "8", true)]
#[case(Some(7.5), "LessThan", "8", true)]
#[case(Some(8.0), "LessThanOrEqual", "8", true)]
#[case(Some(8.5), "Equal", "8.5", true)]
#[case(Some(8.0), "NotEqual", "8.5", true)]
#[case(Some(0.0), "Equal", "0", true)]
#[case(None, "Equal", "0", false)]
#[case(None, "NotEqual", "8", false)]
#[case(None, "LessThan", "8", false)]
fn rating_resolves_per_user_and_excludes_unrated_items(
    #[case] stored: Option<f64>,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let mut operand = item();
    if let Some(stored) = stored {
        operand.rating_by_user.insert(USER_ID_N.to_owned(), stored);
    }
    let rule = compile_with(&user_rule("Rating", op, target), "");
    assert_eq!(eval(&rule, &operand), expected);
}

#[rstest]
#[case("not-a-number")]
#[case("NaN")]
#[case("Infinity")]
fn rating_rejects_invalid_numeric_target(#[case] target: &str) {
    assert!(matches!(
        rejected_with(&user_rule("Rating", "GreaterThan", target), ""),
        EngineError::Invalid(_)
    ));
}

fn last_played(when: f64) -> Operand {
    let mut operand = item();
    operand
        .last_played_date_by_user
        .insert(USER_ID_N.to_owned(), when);
    operand
}

#[test]
fn last_played_date_never_played_matches_nothing() {
    let never_played = item();
    let played = last_played(utc(2024, 1, 15, 12, 0, 0));
    let before = compile_with(&user_rule("LastPlayedDate", "Before", "2024-06-01"), "");
    let after = compile_with(&user_rule("LastPlayedDate", "After", "2024-06-01"), "");
    assert!(!eval(&before, &never_played));
    assert!(!eval(&after, &never_played));
    assert!(eval(&before, &played));
    assert!(!eval(&after, &played));
}

#[test]
fn last_played_date_equal_matches_any_time_within_target_utc_day() {
    let rule = compile_with(&user_rule("LastPlayedDate", "Equal", "2024-01-15"), "");
    assert!(eval(&rule, &last_played(utc(2024, 1, 15, 12, 0, 0))));
}

#[rstest]
#[case(2024, 1, 15, 12, false)] // within the target day -> excluded
#[case(2024, 1, 15, 0, false)] // exactly midnight, still within the day
#[case(2024, 1, 16, 0, true)] // next day -> matches
#[case(2024, 1, 14, 23, true)] // previous day -> matches
fn last_played_date_not_equal_excludes_the_whole_target_utc_day(
    #[case] year: i32,
    #[case] month: u32,
    #[case] day: u32,
    #[case] hour: u32,
    #[case] expected: bool,
) {
    let rule = compile_with(&user_rule("LastPlayedDate", "NotEqual", "2024-01-15"), "");
    assert_eq!(
        eval(&rule, &last_played(utc(year, month, day, hour, 0, 0))),
        expected
    );
}

#[test]
fn last_played_date_not_equal_does_not_match_never_played_items() {
    let rule = compile_with(&user_rule("LastPlayedDate", "NotEqual", "2024-01-15"), "");
    assert!(!eval(&rule, &item()));
}

#[rstest]
#[case("1080p", "GreaterThan", "720p", true)]
#[case("720p", "GreaterThan", "1080p", false)]
#[case("4K", "GreaterThan", "1440p", true)]
#[case("1080p", "GreaterThan", "1080p", false)]
#[case("1080p", "GreaterThanOrEqual", "1080p", true)]
#[case("1080p", "Equal", "1080p", true)]
#[case("1080p", "NotEqual", "720p", true)]
#[case("720p", "LessThan", "1080p", true)]
fn resolution_compares_by_pixel_height(
    #[case] actual: &str,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let operand = Operand {
        resolution: actual.to_owned(),
        ..item()
    };
    assert_eq!(eval(&compile("Resolution", op, target), &operand), expected);
}

#[rstest]
#[case("Equal")]
#[case("NotEqual")]
#[case("GreaterThan")]
#[case("LessThan")]
fn resolution_unknown_matches_nothing_including_not_equal(#[case] op: &str) {
    let rule = compile("Resolution", op, "1080p");
    assert!(!eval(&rule, &item()));
    let other = Operand {
        resolution: "SomethingElse".to_owned(),
        ..item()
    };
    assert!(!eval(&rule, &other));
}

#[test]
fn resolution_rejects_target_outside_the_known_set() {
    assert!(matches!(
        rejected("Resolution", "Equal", "999p"),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case("Framerate", "Equal")]
#[case("Framerate", "NotEqual")]
#[case("Framerate", "GreaterThan")]
#[case("Framerate", "LessThan")]
#[case("SeasonNumber", "Equal")]
#[case("SeasonNumber", "NotEqual")]
#[case("EpisodeNumber", "LessThanOrEqual")]
#[case("TrackNumber", "GreaterThanOrEqual")]
#[case("DiscNumber", "NotEqual")]
fn nullable_number_missing_matches_nothing_including_not_equal(
    #[case] field: &str,
    #[case] op: &str,
) {
    assert!(!eval(&compile(field, op, "3"), &item()));
}

#[rstest]
#[case(23.976, "GreaterThan", "23", true)]
#[case(23.976, "LessThan", "23", false)]
#[case(23.976, "LessThan", "24", true)]
#[case(24.0, "Equal", "24", true)]
#[case(24.0, "NotEqual", "24", false)]
fn framerate_compares_numerically_with_invariant_parsing(
    #[case] actual: f32,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let operand = Operand {
        framerate: Some(actual),
        ..item()
    };
    assert_eq!(eval(&compile("Framerate", op, target), &operand), expected);
}

#[rstest]
#[case("Framerate", "twenty-four")]
#[case("Framerate", "NaN")]
#[case("Framerate", "Infinity")]
#[case("Framerate", "-Infinity")]
#[case("SeasonNumber", "three")]
#[case("EpisodeNumber", "1.5")]
fn nullable_number_rejects_non_numeric_target(#[case] field: &str, #[case] target: &str) {
    assert!(matches!(
        rejected(field, "Equal", target),
        EngineError::Invalid(_)
    ));
}

#[rstest]
#[case(13, "Equal", "13", true)]
#[case(13, "NotEqual", "13", false)]
#[case(11, "LessThanOrEqual", "11", true)]
#[case(12, "LessThanOrEqual", "11", false)]
#[case(12, "GreaterThan", "11", true)]
#[case(0, "Equal", "0", true)]
#[case(0, "LessThan", "1", true)]
fn season_number_compares_the_parsed_number(
    #[case] season: i32,
    #[case] op: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    let operand = Operand {
        season_number: Some(season),
        ..Operand::new("episode")
    };
    assert_eq!(
        eval(&compile("SeasonNumber", op, target), &operand),
        expected
    );
}

fn tagged(tags: &[&str], parent_tags: &[&str]) -> Operand {
    Operand {
        tags: strings(tags),
        parent_tags: strings(parent_tags).into(),
        ..item()
    }
}

#[test]
fn tags_including_parent_ors_item_and_parent_for_positive_operators() {
    let rule = compile_with(
        &Expression {
            include_parent_tags: Some(true),
            ..Expression::new("Tags", "Equal", "Anime")
        },
        "",
    );
    assert!(eval(&rule, &tagged(&[], &["Anime"])));
    assert!(eval(&rule, &tagged(&["Anime"], &[])));
    assert!(!eval(&rule, &tagged(&["Drama"], &["Comedy"])));
}

#[test]
fn tags_including_parent_ands_item_and_parent_for_negative_operators() {
    let rule = compile_with(
        &Expression {
            include_parent_tags: Some(true),
            ..Expression::new("Tags", "NotEqual", "Anime")
        },
        "",
    );
    assert!(!eval(&rule, &tagged(&["Anime"], &[])));
    assert!(!eval(&rule, &tagged(&[], &["Anime"])));
    assert!(eval(&rule, &tagged(&["Drama"], &["Comedy"])));
    assert!(eval(&rule, &item()));
}

#[test]
fn tags_only_parent_ignores_the_items_own_tags() {
    let rule = compile_with(
        &Expression {
            only_parent_tags: Some(true),
            include_parent_tags: Some(true),
            ..Expression::new("Tags", "Equal", "Anime")
        },
        "",
    );
    assert!(!eval(&rule, &tagged(&["Anime"], &[])));
    assert!(eval(&rule, &tagged(&[], &["Anime"])));
}

#[test]
fn tags_only_parent_with_no_parent_source_matches_nothing() {
    let rule = compile_with(
        &Expression {
            only_parent_tags: Some(true),
            ..Expression::new("Tags", "Equal", "Anime")
        },
        "",
    );
    assert!(!eval(&rule, &tagged(&["Anime"], &[])));
    assert!(!eval(&rule, &tagged(&[], &["Anime"])));
}

#[test]
fn genres_including_parent_ors_item_and_parent() {
    let rule = compile_with(
        &Expression {
            include_parent_genres: Some(true),
            ..Expression::new("Genres", "Contains", "jazz")
        },
        "",
    );
    let genres = |own: &[&str], parent: &[&str]| Operand {
        genres: strings(own),
        parent_genres: strings(parent).into(),
        ..item()
    };
    assert!(eval(&rule, &genres(&[], &["Smooth Jazz"])));
    assert!(!eval(&rule, &genres(&["Rock"], &["Blues"])));
}

fn favorites(own: bool, parent: bool, user_n: &str) -> Operand {
    let mut operand = item();
    operand.is_favorite_by_user.insert(user_n.to_owned(), own);
    operand
        .parent_is_favorite_by_user
        .insert(user_n.to_owned(), parent);
    operand
}

fn favorite_rule(op: &str, target: &str, include: bool, only: bool) -> Expression {
    Expression {
        include_parent_favorite: include.then_some(true),
        only_parent_favorite: only.then_some(true),
        ..user_rule("IsFavorite", op, target)
    }
}

#[rstest]
#[case("Equal", "true", true, false, true)]
#[case("Equal", "true", false, true, true)]
#[case("Equal", "true", false, false, false)]
#[case("Equal", "true", true, true, true)]
#[case("NotEqual", "false", true, false, true)]
#[case("NotEqual", "false", false, true, true)]
#[case("NotEqual", "false", false, false, false)]
#[case("NotEqual", "false", true, true, true)]
fn is_favorite_including_parent_ors_own_and_parent_when_wanting_favorites(
    #[case] op: &str,
    #[case] target: &str,
    #[case] own: bool,
    #[case] parent: bool,
    #[case] expected: bool,
) {
    let rule = compile_with(&favorite_rule(op, target, true, false), "");
    assert_eq!(eval(&rule, &favorites(own, parent, USER_ID_N)), expected);
}

#[rstest]
#[case("Equal", "false", false, false, true)]
#[case("Equal", "false", true, false, false)]
#[case("Equal", "false", false, true, false)]
#[case("Equal", "false", true, true, false)]
#[case("NotEqual", "true", false, false, true)]
#[case("NotEqual", "true", true, false, false)]
#[case("NotEqual", "true", false, true, false)]
#[case("NotEqual", "true", true, true, false)]
fn is_favorite_including_parent_ands_own_and_parent_when_excluding_favorites(
    #[case] op: &str,
    #[case] target: &str,
    #[case] own: bool,
    #[case] parent: bool,
    #[case] expected: bool,
) {
    let rule = compile_with(&favorite_rule(op, target, true, false), "");
    assert_eq!(eval(&rule, &favorites(own, parent, USER_ID_N)), expected);
}

#[rstest]
#[case("Equal", "true", true, false, false)]
#[case("Equal", "true", false, true, true)]
#[case("Equal", "false", true, false, true)]
#[case("Equal", "false", false, true, false)]
#[case("NotEqual", "false", false, true, true)]
#[case("NotEqual", "true", true, false, true)]
fn is_favorite_only_parent_ignores_the_items_own_flag(
    #[case] op: &str,
    #[case] target: &str,
    #[case] own: bool,
    #[case] parent: bool,
    #[case] expected: bool,
) {
    let rule = compile_with(&favorite_rule(op, target, true, true), "");
    assert_eq!(eval(&rule, &favorites(own, parent, USER_ID_N)), expected);
}

#[rstest]
#[case("true", false, false)]
#[case("true", true, true)]
#[case("false", false, false)]
#[case("false", true, true)]
fn is_favorite_only_parent_with_no_parent_source_matches_nothing(
    #[case] target: &str,
    #[case] own: bool,
    #[case] parent: bool,
) {
    let rule = compile_with(&favorite_rule("Equal", target, false, true), "");
    assert!(!eval(&rule, &favorites(own, parent, USER_ID_N)));
}

#[test]
fn is_favorite_including_parent_is_per_user_with_false_default() {
    let other_user_n = uuid::Uuid::new_v4().simple().to_string();
    let rule = compile_with(&favorite_rule("Equal", "true", true, false), "");
    let mut favorited_by_other_user = item();
    favorited_by_other_user
        .parent_is_favorite_by_user
        .insert(other_user_n, true);
    assert!(!eval(&rule, &favorited_by_other_user));
    assert!(!eval(&rule, &item()));
    let exclude_rule = compile_with(&favorite_rule("Equal", "false", true, false), "");
    assert!(eval(&exclude_rule, &favorited_by_other_user));
}

#[test]
fn is_favorite_including_parent_without_user_id_falls_back_to_default_user_id() {
    let rule = compile_with(
        &Expression {
            include_parent_favorite: Some(true),
            ..Expression::new("IsFavorite", "Equal", "true")
        },
        USER_ID_DASHED,
    );
    assert!(eval(&rule, &favorites(false, true, USER_ID_N)));
    assert!(!eval(&rule, &favorites(false, false, USER_ID_N)));
}

#[test]
fn is_favorite_including_parent_still_rejects_bad_target_and_operator() {
    for rule in [
        favorite_rule("Equal", "yes", true, false),
        favorite_rule("Contains", "true", true, false),
        favorite_rule("Equal", "yes", true, true),
    ] {
        assert!(matches!(rejected_with(&rule, ""), EngineError::Invalid(_)));
    }
}

#[test]
fn is_favorite_without_parent_option_ignores_ancestor_favorites() {
    let rule = compile_with(&user_rule("IsFavorite", "Equal", "true"), "");
    assert!(!eval(&rule, &favorites(false, true, USER_ID_N)));
    assert!(eval(&rule, &favorites(true, false, USER_ID_N)));
}

#[test]
fn parent_favorite_flags_on_other_fields_are_ignored() {
    let tags = compile_with(
        &Expression {
            include_parent_favorite: Some(true),
            only_parent_favorite: Some(true),
            ..Expression::new("Tags", "Equal", "Anime")
        },
        "",
    );
    assert!(eval(&tags, &tagged(&["Anime"], &[])));
    assert!(!eval(&tags, &tagged(&[], &["Anime"])));
    let play_count = compile_with(
        &Expression {
            include_parent_favorite: Some(true),
            ..user_rule("PlayCount", "GreaterThan", "2")
        },
        "",
    );
    let mut played = item();
    played.play_count_by_user.insert(USER_ID_N.to_owned(), 3);
    played
        .parent_is_favorite_by_user
        .insert(USER_ID_N.to_owned(), true);
    assert!(eval(&play_count, &played));
    assert!(!eval(&play_count, &item()));
}

#[test]
fn library_name_evaluates_against_the_library_names_list() {
    let operand = Operand {
        library_names: strings(&["Movies", "4K Movies"]).into(),
        ..item()
    };
    assert!(eval(&compile("LibraryName", "Equal", "movies"), &operand));
    assert!(eval(
        &compile("LibraryName", "Equal", "4K Movies"),
        &operand
    ));
    assert!(eval(&compile("LibraryName", "Contains", "4k"), &operand));
    assert!(!eval(&compile("LibraryName", "Equal", "Music"), &operand));
    assert!(eval(&compile("LibraryName", "NotEqual", "Music"), &operand));
}

#[test]
fn audio_languages_only_default_evaluates_default_audio_languages_instead() {
    let operand = Operand {
        audio_languages: strings(&["eng", "jpn"]),
        default_audio_languages: strings(&["jpn"]),
        ..item()
    };
    let default_only = |target: &str| {
        compile_with(
            &Expression {
                only_default_audio_language: Some(true),
                ..Expression::new("AudioLanguages", "Equal", target)
            },
            "",
        )
    };
    assert!(!eval(&default_only("eng"), &operand));
    assert!(eval(&compile("AudioLanguages", "Equal", "eng"), &operand));
    assert!(eval(&default_only("jpn"), &operand));
}

#[test]
fn unknown_field_name_throws() {
    assert!(matches!(
        rejected("NoSuchField", "Equal", "x"),
        EngineError::Invalid(_)
    ));
}

// ----- EngineInternalsTests -----

#[rstest]
#[case("sci", true)] // lowercase needle, mixed-case haystack
#[case("SCI-FI", true)] // uppercase needle
#[case("Action", true)] // whole element
#[case("ction", true)] // proper substring, not anchored to word start
#[case("drama", false)] // absent
#[case("Action Movie", false)] // needle longer than any element
fn any_item_contains_matches_substring_of_any_element_ignoring_case(
    #[case] value: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        any_item_contains(&strings(&["Action", "Sci-Fi"]), Some(value)).expect("a value"),
        expected
    );
}

#[rstest]
#[case("Action", true)]
#[case("action", true)] // OrdinalIgnoreCase
#[case("ACTION", true)]
#[case("Act", false)] // prefix of an element is not a match
#[case("Action Movie", false)] // element is a prefix of the needle
#[case("", false)]
fn any_item_equals_requires_whole_element_match_ignoring_case(
    #[case] value: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        any_item_equals(&strings(&["Action", "Sci-Fi"]), Some(value)),
        expected
    );
}

#[test]
fn any_collection_and_playlist_equals_strip_affixes_before_comparing_unlike_any_item_equals() {
    let list = strings(&["Marvel [Smart]"]);
    let affixes = NameAffixes::default();
    assert!(!any_item_equals(&list, Some("Marvel")));
    assert!(any_container_equals(&list, Some("Marvel"), &affixes));
    assert!(any_container_equals(
        &list,
        Some("marvel [smart]"),
        &affixes
    ));
    assert!(!any_container_equals(&list, Some("DC"), &affixes));
}

#[test]
fn only_item_equals_empty_or_blank_only_list_returns_false() {
    assert!(!only_item_equals(&[], Some("Action"), None));
    assert!(!only_item_equals(&strings(&[""]), Some("Action"), None));
    assert!(!only_item_equals(&[], Some(""), None));
}

#[test]
fn only_item_equals_ignores_empty_entries_when_counting_the_sole_value() {
    assert!(only_item_equals(
        &strings(&["", "Action"]),
        Some("action"),
        None
    ));
}

#[test]
fn only_item_equals_two_entries_returns_false_even_when_they_are_duplicates() {
    assert!(!only_item_equals(
        &strings(&["Action", "Action"]),
        Some("Action"),
        None
    ));
    assert!(!only_item_equals(
        &strings(&["Action", "Drama"]),
        Some("Action"),
        None
    ));
}

#[test]
fn only_collection_and_playlist_equals_strip_affixes_unlike_only_item_equals() {
    let affixes = NameAffixes::default();
    assert!(!only_item_equals(
        &strings(&["Marvel [Smart]"]),
        Some("Marvel"),
        None
    ));
    assert!(only_item_equals(
        &strings(&["Marvel [Smart]"]),
        Some("Marvel"),
        Some(&affixes)
    ));
    assert!(!only_item_equals(
        &strings(&["Marvel [Smart]", "DC [Smart]"]),
        Some("Marvel"),
        Some(&affixes)
    ));
}

#[rstest]
#[case("Action", true)]
#[case("action", false)]
#[case("(?i)action", true)]
#[case("^Sci", true)]
#[case("^ction", false)]
#[case("^Action$", true)]
#[case("^Sci$", false)]
fn any_regex_match_is_case_sensitive_and_honours_anchors(
    #[case] pattern: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        any_regex_match(&strings(&["Action", "Sci-Fi"]), Some(pattern)).expect("a valid pattern"),
        expected
    );
}

#[test]
fn any_regex_match_empty_list_matches_the_pattern_against_the_empty_string() {
    assert!(any_regex_match(&[], Some("^$")).expect("valid"));
    assert!(!any_regex_match(&[], Some("Action")).expect("valid"));
}

#[test]
fn any_regex_match_empty_element_is_tested() {
    assert!(any_regex_match(&strings(&[""]), Some("^$")).expect("valid"));
    assert!(any_regex_match(&strings(&["Action"]), Some("^Action$")).expect("valid"));
}

#[test]
fn any_regex_match_invalid_pattern_throws_naming_the_pattern() {
    let err = any_regex_match(&strings(&["Action"]), Some("[unterminated")).expect_err("invalid");
    assert!(err.to_string().contains("[unterminated"), "{err}");
}

/// Upstream's 1 s match timeout is fancy-regex's backtracking budget here.
/// Upstream's pattern never runs unbounded: fancy-regex hands it to the
/// linear-time engine, which answers "no match" at once where .NET's
/// backtracker times out.
#[test]
fn any_regex_match_catastrophic_backtracking_pattern_returns_instead_of_running_unbounded() {
    let input = format!("{}!", "a".repeat(40));
    let started = Instant::now();
    let result = any_regex_match(&[input], Some(r"^(a+)+$"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "unbounded: {:?}",
        started.elapsed()
    );
    match result {
        Ok(matched) => assert!(!matched),
        Err(err) => assert!(err.to_string().contains("timed out"), "{err}"),
    }
}

/// A pattern only the backtracker can run (a lookahead inside the loop)
/// exhausts the budget: upstream's timeout error, naming the pattern, and not
/// reported as an invalid pattern.
#[test]
fn any_regex_match_timeout_is_not_reported_as_an_invalid_pattern() {
    let input = format!("{}!", "a".repeat(40));
    let started = Instant::now();
    let err = any_regex_match(&[input], Some(r"^(?:(?=a)a+)+b")).expect_err("times out");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "unbounded: {:?}",
        started.elapsed()
    );
    let message = err.to_string();
    assert!(message.contains("^(?:(?=a)a+)+b"), "{message}");
    assert!(message.contains("timed out"), "{message}");
    assert!(!message.contains("Invalid regex pattern"), "{message}");
}

#[rstest]
#[case(Some("Action Movie"), Some("Drama;Action"), true)]
#[case(Some("Action Movie"), Some("Drama;Comedy"), false)]
#[case(Some("Action"), Some("ACTION"), true)]
#[case(Some("Action"), Some("act"), true)]
#[case(Some("Act"), Some("Action"), false)]
#[case(Some("Action"), Some("  Action  "), true)]
#[case(Some("Action"), Some("Drama ; Action ; Comedy"), true)]
#[case(Some("Action"), Some(";Action;"), true)]
#[case(Some("Action"), Some("Action;"), true)]
#[case(Some("Action"), Some(";;Drama;;Action;;"), true)]
#[case(Some("Action"), Some(";"), false)]
#[case(Some("Action"), Some(";;;"), false)]
#[case(Some("Action"), Some(" ; ; "), false)]
#[case(Some("Action"), Some(" "), false)]
#[case(Some(""), Some("Action"), false)]
#[case(None, Some("Action"), false)]
#[case(Some("Action"), Some(""), false)]
#[case(Some("Action"), None, false)]
fn string_is_in_list_splits_on_semicolon_trims_entries_and_matches_partially_ignoring_case(
    #[case] field: Option<&str>,
    #[case] target: Option<&str>,
    #[case] expected: bool,
) {
    assert_eq!(string_is_in_list(field, target), expected);
}

#[rstest]
#[case("Action|Sci-Fi", Some("Drama;Action"), true)]
#[case("Action|Sci-Fi", Some("Drama;Comedy"), false)]
#[case("Action|Sci-Fi", Some("sci"), true)]
#[case("Action|Sci-Fi", Some("ACTION"), true)]
#[case("Act|Sci", Some("Action"), false)]
#[case("Action|Sci-Fi", Some(" Drama ; Action "), true)]
#[case("Action|Sci-Fi", Some(";;Action;;"), true)]
#[case("Action|Sci-Fi", Some(" ; ; "), false)]
#[case("Action|Sci-Fi", Some(";"), false)]
#[case("Action|Sci-Fi", Some(""), false)]
#[case("Action|Sci-Fi", None, false)]
fn any_item_is_in_list_matches_any_element_against_any_semicolon_separated_entry(
    #[case] pipe_separated: &str,
    #[case] target: Option<&str>,
    #[case] expected: bool,
) {
    let collection: Vec<String> = pipe_separated.split('|').map(str::to_owned).collect();
    assert_eq!(any_item_is_in_list(&collection, target), expected);
}

#[test]
fn any_item_is_in_list_empty_collection_returns_false() {
    assert!(!any_item_is_in_list(&[], Some("Action")));
    assert!(!any_item_is_in_list(&[], Some("")));
}

#[test]
fn any_item_contains_and_any_item_equals_disagree_on_a_null_target_value() {
    let list = strings(&["Action"]);
    assert!(!any_item_equals(&list, None));
    assert!(matches!(
        any_item_contains(&list, None),
        Err(EngineError::Evaluation(_))
    ));
}

// ----- Ferrofin's own: the .NET parsing the rules rely on -----

#[rstest]
#[case("13", Some(13))]
#[case(" 13 ", Some(13))]
#[case("+13", Some(13))]
#[case("-13", Some(-13))]
#[case("2147483647", Some(i32::MAX))]
#[case("2147483648", None)]
#[case("1.5", None)]
#[case("1,000", None)]
#[case("", None)]
#[case("-", None)]
fn parse_int_is_dotnet_int_try_parse(#[case] text: &str, #[case] expected: Option<i32>) {
    assert_eq!(parse_int(text), expected);
}

#[rstest]
#[case("2024-01-15", true)]
#[case("2024-02-29", true)]
#[case("2023-02-29", false)]
#[case("0000-01-01", false)]
#[case("2024-1-15", false)]
#[case(" 2024-01-15", false)]
#[case("2024/01/15", false)]
fn parse_date_is_try_parse_exact_yyyy_mm_dd(#[case] text: &str, #[case] valid: bool) {
    assert_eq!(parse_date(text).is_some(), valid);
}

/// `Enum.TryParse<ExpressionType>` also reads a number and a comma list.
#[rstest]
#[case("13", true)]
#[case(" Equal ", true)]
#[case("Add, Equal", true)]
#[case("equal", false)]
fn numeric_operator_accepts_what_enum_try_parse_accepts(#[case] op: &str, #[case] compiles: bool) {
    let result = compile_rule(
        &Expression::new("ProductionYear", op, "2000"),
        "",
        &affixes(),
    );
    assert_eq!(result.is_ok(), compiles, "{op}");
}

#[test]
fn numeric_operator_that_is_no_comparison_is_rejected() {
    assert!(matches!(
        rejected("ProductionYear", "Add", "2000"),
        EngineError::Invalid(_)
    ));
}

#[test]
fn weekday_of_a_timestamp_out_of_range_fails_the_evaluation() {
    let rule = compile("DateCreated", "Weekday", "1");
    assert!(matches!(
        rule.matches(&created(1e15)),
        Err(EngineError::Evaluation(_))
    ));
}

#[test]
fn name_equal_matches_a_container_by_its_base_name() {
    let playlist = Operand {
        item_type: "Playlist".to_owned(),
        ..Operand::new("Marvel [Smart]")
    };
    let movie = Operand {
        item_type: "Movie".to_owned(),
        ..Operand::new("Marvel [Smart]")
    };
    assert!(eval(&compile("Name", "Equal", "Marvel"), &playlist));
    assert!(!eval(&compile("Name", "Equal", "Marvel"), &movie));
    assert!(eval(&compile("Name", "NotEqual", "Marvel"), &movie));
}

#[test]
fn per_user_dictionary_members_take_no_operator() {
    assert!(matches!(
        rejected("PlayCountByUser", "Contains", "x"),
        EngineError::Invalid(_)
    ));
    assert!(matches!(
        rejected("PlayCountByUser", "Equal", "x"),
        EngineError::Invalid(_)
    ));
}

#[test]
fn member_lookup_ignores_case_like_property_or_field() {
    assert!(member("productionyear").is_some());
    assert!(member("NoSuchMember").is_none());
    let rule = compile("productionyear", "Equal", "0");
    assert!(eval(&rule, &item()));
}
