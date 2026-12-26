// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/NaturalStringComparerTests.cs`, transliterated.
//!
//! Left out: `Nulls_SortBeforeEverything_AndTwoNullsAreEqual`, because a
//! Rust `&str` is never null. `ComparisonIsAntisymmetricAndReflexive_AcrossEveryBranch`
//! keeps its sample without the null.

use rstest::rstest;

use super::*;

/// The items in the shared natural order (LINQ's stable `OrderBy`).
fn sorted(items: &[&str]) -> Vec<String> {
    let mut items: Vec<&str> = items.to_vec();
    items.sort_by(|a, b| natural_cmp(a, b));
    items.into_iter().map(str::to_owned).collect()
}

#[rstest]
#[case("Season")]
#[case("Part")]
#[case("Volume")]
#[case("Episode")]
#[case("Chapter")]
fn embedded_numbers_compare_numerically_not_as_text(#[case] prefix: &str) {
    let (ten, two, one) = (
        format!("{prefix} 10"),
        format!("{prefix} 2"),
        format!("{prefix} 1"),
    );
    assert_eq!(
        sorted(&[ten.as_str(), two.as_str(), one.as_str()]),
        vec![one, two, ten]
    );
}

#[test]
fn leading_numbers_still_compare_numerically() {
    assert_eq!(
        sorted(&["12 Angry Men", "10 Cloverfield Lane", "2 Fast 2 Furious"]),
        ["2 Fast 2 Furious", "10 Cloverfield Lane", "12 Angry Men"]
    );
}

#[test]
fn pure_numeric_strings_compare_numerically() {
    assert_eq!(sorted(&["100", "10", "2", "1"]), ["1", "2", "10", "100"]);
}

#[test]
fn multiple_number_runs_compare_left_to_right() {
    assert_eq!(
        sorted(&["Show S10E1", "Show S1E10", "Show S2E1", "Show S1E2"]),
        ["Show S1E2", "Show S1E10", "Show S2E1", "Show S10E1"]
    );
}

#[test]
fn text_before_the_number_decides_first() {
    assert_eq!(sorted(&["Beta 2", "Alpha 10"]), ["Alpha 10", "Beta 2"]);
}

#[test]
fn numbered_items_sort_before_unnumbered_ones() {
    assert_eq!(sorted(&["Alpha", "2 Fast"]), ["2 Fast", "Alpha"]);
    assert_eq!(natural_cmp("2 Fast", "Alpha"), Ordering::Less);
    assert_eq!(natural_cmp("Alpha", "2 Fast"), Ordering::Greater);
}

#[rstest]
#[case("2 Fast")]
#[case("٢ Fast")]
#[case("२ Fast")]
fn numbered_items_sort_before_letters_in_every_script(#[case] numbered: &str) {
    assert_eq!(natural_cmp(numbered, "Alpha"), Ordering::Less);
    assert_eq!(natural_cmp("Alpha", numbered), Ordering::Greater);
    assert_eq!(sorted(&["Alpha", numbered]), [numbered, "Alpha"]);
}

#[test]
fn punctuation_keeps_its_ordinal_position_ahead_of_digits() {
    assert_eq!(natural_cmp("!Bang", "2 Fast"), Ordering::Less);
    assert_eq!(
        sorted(&["Alpha", "2 Fast", "!Bang"]),
        ["!Bang", "2 Fast", "Alpha"]
    );
}

#[test]
fn shorter_string_sorts_first_when_it_is_a_prefix() {
    assert_eq!(
        sorted(&["Rocky 10", "Rocky 2", "Rocky"]),
        ["Rocky", "Rocky 2", "Rocky 10"]
    );
}

#[test]
fn zero_padding_does_not_change_numeric_value() {
    assert_eq!(
        sorted(&["Season 10", "Season 02"]),
        ["Season 02", "Season 10"]
    );
    assert_eq!(
        sorted(&["Season 8", "Season 007"]),
        ["Season 007", "Season 8"]
    );
}

#[test]
fn zero_padding_breaks_an_otherwise_exact_tie_rather_than_comparing_equal() {
    assert_ne!(natural_cmp("Season 02", "Season 2"), Ordering::Equal);
    assert_eq!(
        natural_cmp("Season 2", "Season 02").reverse(),
        natural_cmp("Season 02", "Season 2")
    );
}

#[test]
fn digit_runs_too_large_for_an_int_still_compare_numerically() {
    let big = "Item 99999999999999999999";
    let bigger = "Item 999999999999999999999";
    assert_eq!(natural_cmp(big, bigger), Ordering::Less);
    assert_eq!(natural_cmp(bigger, big), Ordering::Greater);
    assert_eq!(sorted(&[bigger, big]), [big, bigger]);
}

#[test]
fn non_ascii_digits_compare_by_numeric_value_not_by_code_unit() {
    let (two, ten, padded_two) = ("Track ٢", "Track ١٠", "Track ٠٢");
    assert_eq!(natural_cmp(two, ten), Ordering::Less);
    assert_eq!(natural_cmp(padded_two, "Track 10"), Ordering::Less);
    assert_eq!(sorted(&[ten, two]), [two, ten]);
}

#[test]
fn non_ascii_leading_zeros_are_stripped_by_value_so_run_length_reflects_the_number() {
    assert_eq!(natural_cmp("٠٠٥", "١٢"), Ordering::Less); // 5 < 12
    assert_eq!(natural_cmp("١٢", "٠٠٥"), Ordering::Greater);
}

#[test]
fn supplementary_plane_digits_are_not_recognised_and_compare_as_text() {
    let math_two = format!("Track {}", '\u{1D7D2}'); // upstream's 0x1D7D0 + 2, a mathematical bold digit
    assert_eq!(natural_cmp("Track ٢", "Track 10"), Ordering::Less);
    assert_eq!(natural_cmp(&math_two, "Track 10"), Ordering::Greater);
}

#[test]
fn devanagari_digits_also_compare_numerically() {
    assert_eq!(natural_cmp("भाग २", "भाग १०"), Ordering::Less);
}

#[test]
fn digits_from_different_scripts_compare_by_value() {
    assert_eq!(natural_cmp("١", "2"), Ordering::Less);
}

#[test]
fn ascii_digits_still_sort_numerically_in_strings_containing_non_ascii_text() {
    assert_eq!(sorted(&["مسلسل 10", "مسلسل 2"]), ["مسلسل 2", "مسلسل 10"]);
}

#[test]
fn comparison_is_case_insensitive_for_the_shared_instance() {
    assert_eq!(natural_cmp("season 2", "SEASON 2"), Ordering::Equal);
}

#[test]
fn case_sensitive_instance_distinguishes_case_but_still_compares_numbers_numerically() {
    assert_ne!(
        natural_cmp_with("season 2", "SEASON 2", false),
        Ordering::Equal
    );
    assert_eq!(
        natural_cmp_with("Season 2", "Season 10", false),
        Ordering::Less
    );
}

#[test]
fn empty_string_sorts_before_any_content_and_equals_itself() {
    assert_eq!(natural_cmp("", "a"), Ordering::Less);
    assert_eq!(natural_cmp("", ""), Ordering::Equal);
}

#[test]
fn comparison_is_antisymmetric_and_reflexive_across_every_branch() {
    let sample = [
        "",
        "Season 2",
        "Season 10",
        "Season 02",
        "season 2",
        "2 Fast",
        "10 Cloverfield",
        "Alpha",
        "Rocky",
        "Rocky 2",
        "Show S1E2",
        "Show S1E10",
    ];
    for a in sample {
        assert_eq!(natural_cmp(a, a), Ordering::Equal, "{a:?}");
        for b in sample {
            assert_eq!(
                natural_cmp(a, b),
                natural_cmp(b, a).reverse(),
                "{a:?} vs {b:?}"
            );
        }
    }
}

#[test]
fn sorting_is_independent_of_the_starting_arrangement() {
    let items = [
        "Season 10",
        "Season 2",
        "Rocky",
        "2 Fast",
        "Alpha",
        "Rocky 2",
        "Season 1",
    ];
    let forward = sorted(&items);
    let reversed_items: Vec<&str> = items.iter().rev().copied().collect();
    let reversed = sorted(&reversed_items);
    assert_eq!(forward, reversed);
    assert_eq!(
        forward,
        [
            "2 Fast",
            "Alpha",
            "Rocky",
            "Rocky 2",
            "Season 1",
            "Season 2",
            "Season 10"
        ]
    );
}
