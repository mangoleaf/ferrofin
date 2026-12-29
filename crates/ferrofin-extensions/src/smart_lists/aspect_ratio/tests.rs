// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3.

//! Upstream `Core/QueryEngine/AspectRatioTests.cs`: its `AspectRatioTypes`
//! cases. The `CompileRule_*` cases test the rule engine and come over with
//! it.

use rstest::rstest;

use super::{evaluate, is_valid, is_valid_list};

#[rstest]
#[case("16:9", true)]
#[case("2.35:1", true)]
#[case("80:29", true)]
#[case(" 9 : 16 ", true)]
#[case("", false)]
#[case("16", false)]
#[case("16:0", false)]
#[case("-16:9", false)]
fn is_valid_requires_two_positive_components(#[case] value: &str, #[case] expected: bool) {
    assert_eq!(is_valid(value), expected);
}

#[rstest]
#[case("100000:1", true)]
#[case("1:100000", true)]
#[case("0.0001:1", true)]
#[case("100001:1", false)]
#[case("1:100001", false)]
#[case("0.00009:1", false)]
#[case("99999999999999999999:1", false)]
fn is_valid_rejects_components_outside_supported_range(
    #[case] value: &str,
    #[case] expected: bool,
) {
    assert_eq!(is_valid(value), expected);
}

#[test]
fn evaluate_ratios_differing_beyond_supported_precision_compare_equal() {
    let over_specified = "1.0000000000000000000000000001:1.0000000000000000000000000002";
    let target = "1:1.0000000000000000000000000001";
    assert!(evaluate(over_specified, target, "Equal"));
    assert!(!evaluate(over_specified, target, "GreaterThan"));
    assert!(!evaluate(over_specified, target, "LessThan"));
}

#[test]
fn evaluate_differences_within_supported_precision_stay_exact() {
    assert!(evaluate("1.00000001:1", "1:1", "GreaterThan"));
    assert!(evaluate("1:1.00000001", "1:1", "LessThan"));
    assert!(evaluate("1.00000001:1", "1.00000002:1", "LessThan"));
    assert!(evaluate(
        "99999.99999999:0.0001",
        "99999.99999998:0.0001",
        "GreaterThan"
    ));
}

#[test]
fn evaluate_near_overflow_components_stay_ordered() {
    assert!(evaluate("100000:0.0001", "99999:0.0001", "GreaterThan"));
    assert!(evaluate("0.0001:100000", "0.0001:99999", "LessThan"));
}

#[test]
fn evaluate_extreme_item_ratio_never_matches() {
    assert!(!evaluate(
        "99999999999999999999:0.0000000001",
        "1:1",
        "GreaterThan"
    ));
}

/// `CompileRule_RatioComparisonsUseNumericProportions` and
/// `CompileRule_MembershipUsesExactNumericRatios`, at the comparison the
/// compiled rule calls.
#[rstest]
#[case("Equal", "160:58", "80:29", true)]
#[case("NotEqual", "16:9", "4:3", true)]
#[case("LessThan", "9:16", "1:1", true)]
#[case("GreaterThan", "80:29", "2.40:1", true)]
#[case("GreaterThanOrEqual", "16:9", "32:18", true)]
#[case("LessThanOrEqual", "1:1", "1:1", true)]
#[case("IsIn", "16:9", "4:3;32:18", true)]
#[case("IsIn", "2.35:1", "2.3:1;16:9", false)]
#[case("IsNotIn", "80:29", "16:9;4:3", true)]
#[case("IsNotIn", "80:29", "160:58;4:3", false)]
fn evaluate_uses_numeric_proportions(
    #[case] operator: &str,
    #[case] actual: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(evaluate(actual, target, operator), expected);
}

/// `CompileRule_MissingRatioNeverMatches`, for the ratio operators.
#[rstest]
#[case("NotEqual", "16:9")]
#[case("IsNotIn", "16:9;4:3")]
#[case("LessThan", "1:1")]
fn missing_ratio_never_matches(#[case] operator: &str, #[case] target: &str) {
    assert!(!evaluate("", target, operator));
}

#[rstest]
#[case("16:9;4:3", true)]
#[case(" 16:9 ; ; 2.35:1 ", true)]
#[case("16:9;invalid", false)]
#[case("", false)]
#[case(" ; ", false)]
fn is_valid_list_needs_every_entry_valid(#[case] values: &str, #[case] expected: bool) {
    assert_eq!(is_valid_list(values), expected);
}

/// What .NET's `NumberStyles.Number` accepts beyond plain digits.
#[rstest]
#[case("+16:9", true)]
#[case("16+:9", true)]
#[case("1,920:1,080", true)]
#[case(",5:1", false)]
#[case(".5:1", true)]
#[case("5.:1", true)]
#[case(".:1", false)]
#[case("16-:9", false)]
#[case("1e2:1", false)]
#[case("16:9:1", false)]
fn components_parse_as_dotnet_numbers(#[case] value: &str, #[case] expected: bool) {
    assert_eq!(is_valid(value), expected);
}

/// `decimal.Round` rounds half to even at the eighth place.
#[test]
fn rounding_is_half_to_even() {
    // 1.000000005 → 1.00000000 (even), 1.000000015 → 1.00000002.
    assert!(evaluate("1.000000005:1", "1:1", "Equal"));
    assert!(evaluate("1.000000015:1", "1.00000002:1", "Equal"));
    assert!(evaluate("1.0000000051:1", "1.00000001:1", "Equal"));
}
