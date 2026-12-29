// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Display aspect ratios such as `16:9`, `2.35:1` and `80:29`: upstream's
//! `Core/Constants/AspectRatioTypes.cs`.
//!
//! Upstream parses each component as a .NET `decimal`, rejects one outside
//! `[0.0001, 100000]` and rounds it to 8 places, so cross-multiplying two
//! ratios is exact. Here a component is the integer count of 10⁻⁸ units it
//! rounds to, and the cross-products are `i128`s: at most 10¹³ × 10¹³, far
//! inside the type.

use std::cmp::Ordering;

/// 10⁸: one unit of a component is 10⁻⁸ (upstream `MaxScale = 8`).
const SCALE: i128 = 100_000_000;
/// The smallest component, 0.0001, in units.
const MIN_COMPONENT: i128 = SCALE / 10_000;
/// The largest component, 100000, in units.
const MAX_COMPONENT: i128 = 100_000 * SCALE;

/// A parsed ratio: width and height in 10⁻⁸ units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ratio {
    width: i128,
    height: i128,
}

impl Ratio {
    /// Orders two ratios by cross-multiplication (upstream `Compare`).
    fn compare(self, other: Self) -> Ordering {
        (self.width * other.height).cmp(&(other.width * self.height))
    }
}

/// Whether `value` is a `width:height` ratio whose components both parse and
/// lie in the supported range (upstream `IsValid`).
#[must_use]
pub fn is_valid(value: &str) -> bool {
    parse(value).is_some()
}

/// Whether `values` is a non-empty `;`-separated list of valid ratios
/// (upstream `IsValidList`).
#[must_use]
pub fn is_valid_list(values: &str) -> bool {
    let mut entries = list_entries(values).peekable();
    entries.peek().is_some() && entries.all(is_valid)
}

/// Evaluates the ratio comparison `operator` (a SmartLists operator name)
/// of the item's `field_value` against `target_value`: one ratio, or a
/// `;`-separated list for `IsIn`/`IsNotIn` (upstream `Evaluate`).
///
/// An invalid or missing item value never matches, negative operators
/// included, so items without a video stream stay out of aspect-ratio rules.
#[must_use]
pub fn evaluate(field_value: &str, target_value: &str, operator: &str) -> bool {
    let Some(field) = parse(field_value) else {
        return false;
    };
    if matches!(operator, "IsIn" | "IsNotIn") {
        let mut is_in = false;
        let mut any = false;
        for entry in list_entries(target_value) {
            any = true;
            let Some(target) = parse(entry) else {
                return false;
            };
            if field.compare(target) == Ordering::Equal {
                is_in = true;
                break;
            }
        }
        if !any {
            return false;
        }
        return if operator == "IsIn" { is_in } else { !is_in };
    }
    let Some(target) = parse(target_value) else {
        return false;
    };
    let ordering = field.compare(target);
    match operator {
        "Equal" => ordering == Ordering::Equal,
        "NotEqual" => ordering != Ordering::Equal,
        "GreaterThan" => ordering == Ordering::Greater,
        "LessThan" => ordering == Ordering::Less,
        "GreaterThanOrEqual" => ordering != Ordering::Less,
        "LessThanOrEqual" => ordering != Ordering::Greater,
        _ => false,
    }
}

/// `Split(';', RemoveEmptyEntries | TrimEntries)`.
fn list_entries(values: &str) -> impl Iterator<Item = &str> {
    values.split(';').map(str::trim).filter(|e| !e.is_empty())
}

/// Upstream `TryParse`: exactly two `:`-separated components, each a number
/// in range, rounded to 8 places.
fn parse(value: &str) -> Option<Ratio> {
    if value.trim().is_empty() {
        return None;
    }
    let mut parts = value.split(':');
    let (width, height) = (parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let width = parse_component(width.trim())?;
    let height = parse_component(height.trim())?;
    Some(Ratio { width, height })
}

/// One component as .NET's `decimal.TryParse(NumberStyles.Number,
/// InvariantCulture)` reads it (an optional leading or trailing sign,
/// thousands separators in the integer part, an optional fraction), rounded
/// half to even to 8 places (`decimal.Round`) and range-checked. A negative
/// value is out of range, so any accepted value is positive.
fn parse_component(text: &str) -> Option<i128> {
    let (negative, digits) = if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_suffix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('+').or_else(|| text.strip_suffix('+')) {
        (false, rest)
    } else {
        (false, text)
    };
    let (integer, fraction) = match digits.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (digits, ""),
    };
    // Thousands separators: never leading (`,5` does not parse), never in
    // the fraction.
    if integer.starts_with(',') || (integer.is_empty() && fraction.is_empty()) {
        return None;
    }
    let integer: String = integer.chars().filter(|c| *c != ',').collect();
    if !integer.chars().all(|c| c.is_ascii_digit()) || !fraction.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let integer = integer.trim_start_matches('0');
    // Anything past six integer digits is far beyond the range.
    if integer.len() > 6 {
        return None;
    }
    let whole: i128 = if integer.is_empty() {
        0
    } else {
        integer.parse().ok()?
    };
    let kept = &fraction[..fraction.len().min(8)];
    let mut units: i128 = format!("{kept:0<8}").parse().ok()?;
    // Banker's rounding on what is dropped.
    let dropped = &fraction[kept.len()..];
    if let Some(first) = dropped.chars().next() {
        let rest_nonzero = dropped[1..].chars().any(|c| c != '0');
        let round_up = match first {
            '6'..='9' => true,
            '5' => rest_nonzero || units % 2 == 1,
            _ => false,
        };
        if round_up {
            units += 1;
        }
    }
    let value = whole * SCALE + units;
    if negative && value != 0 {
        return None;
    }
    (MIN_COMPONENT..=MAX_COMPONENT)
        .contains(&value)
        .then_some(value)
}

#[cfg(test)]
mod tests;
