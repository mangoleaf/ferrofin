// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The natural string order every name sort uses
//! (`OrderUtilities.NaturalStringComparer`), over UTF-16 code units as .NET
//! compares them.

use std::cmp::Ordering;

use ferrofin_util::string_extensions::{
    decimal_digit_value, is_decimal_digit, is_letter, to_upper_invariant,
};

/// One UTF-16 unit as a `char`; half a surrogate pair is none.
fn unit_char(unit: u16) -> Option<char> {
    char::from_u32(u32::from(unit))
}

/// `char.IsDigit` on one unit: a BMP decimal digit.
fn is_digit(unit: u16) -> bool {
    unit_char(unit).is_some_and(is_decimal_digit)
}

/// `char.IsLetter` on one unit.
fn is_letter_unit(unit: u16) -> bool {
    unit_char(unit).is_some_and(is_letter)
}

/// `CharUnicodeInfo.GetDecimalDigitValue` on a unit known to be a digit.
fn digit_value(unit: u16) -> u32 {
    unit_char(unit)
        .and_then(decimal_digit_value)
        .unwrap_or_default()
}

/// `char.ToUpperInvariant` on one unit: a mapping that leaves the BMP keeps
/// the unit.
fn upper(unit: u16) -> u16 {
    unit_char(unit)
        .map(to_upper_invariant)
        .and_then(|c| u16::try_from(u32::from(c)).ok())
        .unwrap_or(unit)
}

/// The shared case-blind natural comparer (`SharedNaturalComparer`).
#[must_use]
pub fn natural_cmp(x: &str, y: &str) -> Ordering {
    natural_cmp_with(x, y, true)
}

/// `NaturalStringComparer.Compare`: runs of digits compare by value (in any
/// script, leading zeros ignored but breaking an exact tie), a digit sorts
/// before a letter, the rest by code unit, upper-cased when `ignore_case`.
#[must_use]
pub fn natural_cmp_with(x: &str, y: &str, ignore_case: bool) -> Ordering {
    if x == y {
        return Ordering::Equal;
    }
    let x: Vec<u16> = x.encode_utf16().collect();
    let y: Vec<u16> = y.encode_utf16().collect();
    let (mut i, mut j) = (0, 0);
    let mut padding_tie_break = Ordering::Equal;
    while i < x.len() && j < y.len() {
        if is_digit(x[i]) && is_digit(y[j]) {
            let (x_start, y_start) = (i, j);
            while i < x.len() && is_digit(x[i]) {
                i += 1;
            }
            while j < y.len() && is_digit(y[j]) {
                j += 1;
            }
            let (mut x_first, mut y_first) = (x_start, y_start);
            while x_first < i - 1 && digit_value(x[x_first]) == 0 {
                x_first += 1;
            }
            while y_first < j - 1 && digit_value(y[y_first]) == 0 {
                y_first += 1;
            }
            let (x_length, y_length) = (i - x_first, j - y_first);
            if x_length != y_length {
                return x_length.cmp(&y_length);
            }
            for k in 0..x_length {
                let order = digit_value(x[x_first + k]).cmp(&digit_value(y[y_first + k]));
                if order != Ordering::Equal {
                    return order;
                }
            }
            if padding_tie_break == Ordering::Equal {
                padding_tie_break = (i - x_start).cmp(&(j - y_start));
            }
            continue;
        }
        // Digits before letters in every script, not before punctuation.
        if is_digit(x[i]) && is_letter_unit(y[j]) {
            return Ordering::Less;
        }
        if is_letter_unit(x[i]) && is_digit(y[j]) {
            return Ordering::Greater;
        }
        let (cx, cy) = if ignore_case {
            (upper(x[i]), upper(y[j]))
        } else {
            (x[i], y[j])
        };
        if cx != cy {
            return cx.cmp(&cy);
        }
        i += 1;
        j += 1;
    }
    // The shorter remainder first ("Rocky" before "Rocky 2").
    (x.len() - i).cmp(&(y.len() - j)).then(padding_tie_break)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("Episode 2", "Episode 10", Ordering::Less)]
    #[case("Rocky", "Rocky 2", Ordering::Less)]
    #[case("abc", "ABC", Ordering::Equal)]
    #[case("Season 02", "Season 2", Ordering::Greater)]
    #[case("Season 2", "Season 02", Ordering::Less)]
    #[case("0", "000", Ordering::Less)]
    #[case("2 Fast", "Alpha", Ordering::Less)]
    #[case("\u{662} Fast", "Alpha", Ordering::Less)] // Arabic-Indic two
    #[case("\u{662}", "10", Ordering::Less)]
    #[case("\u{660}\u{662}", "2", Ordering::Greater)] // a padded Arabic-Indic two
    #[case("Track 9", "Track 10", Ordering::Less)]
    #[case("a-b", "a1", Ordering::Less)] // punctuation keeps its code-unit order
    fn natural_order(#[case] x: &str, #[case] y: &str, #[case] expected: Ordering) {
        assert_eq!(natural_cmp(x, y), expected);
        assert_eq!(natural_cmp(y, x), expected.reverse());
    }

    #[test]
    fn supplementary_plane_digits_are_not_recognised() {
        // A mathematical bold two compares as text: after an ASCII ten.
        assert_eq!(natural_cmp("\u{1D7D0}", "10"), Ordering::Greater);
    }

    #[test]
    fn case_sensitive_compares_code_units() {
        assert_eq!(natural_cmp_with("a", "B", false), Ordering::Greater);
        assert_eq!(natural_cmp_with("a", "B", true), Ordering::Less);
    }
}
