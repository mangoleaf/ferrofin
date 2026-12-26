//! A .NET `TimeSpan` between the two text forms a plugin's settings carry
//! it in: the constant format `System.Text.Json` writes (`TimeSpan.ToString("c")`,
//! `[-][d.]hh:mm:ss[.fffffff]`, what Ferrofin keeps) and the `xs:duration`
//! `XmlSerializer` writes and reads (`XmlConvert.ToString(TimeSpan)`,
//! `XmlConvert.ToTimeSpan`, `PT15M`). A plugin's XML settings with a
//! `TimeSpan` in the constant format are refused whole by `XmlSerializer`,
//! so an export converts each one, and an adoption converts it back.

use std::fmt::Write as _;

/// Ticks (100 ns) per second.
const TICKS_PER_SECOND: i64 = 10_000_000;
/// Ticks per day.
const TICKS_PER_DAY: i64 = 86_400 * TICKS_PER_SECOND;

/// `text`, a `TimeSpan` in the constant format, as `XmlConvert.ToString`
/// writes it; `None` for text that is not one.
#[must_use]
pub fn to_xsd(text: &str) -> Option<String> {
    constant_ticks(text).map(format_xsd)
}

/// `text`, an `xs:duration` as `XmlConvert.ToTimeSpan` reads it, in the
/// constant format; `None` for text it refuses.
#[must_use]
pub fn from_xsd(text: &str) -> Option<String> {
    xsd_ticks(text).map(format_constant)
}

/// The ticks of a constant-format `TimeSpan`.
fn constant_ticks(text: &str) -> Option<i64> {
    let (negative, rest) = match text.trim().strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.trim()),
    };
    let (days, clock) = match rest.split_once('.') {
        Some((days, clock)) if !days.contains(':') => (digits(days, 8)?, clock),
        _ => (0, rest),
    };
    let (clock, fraction) = match clock.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (clock, None),
    };
    let mut parts = clock.split(':');
    let hours = digits(parts.next()?, 2)?;
    let minutes = digits(parts.next()?, 2)?;
    let seconds = digits(parts.next()?, 2)?;
    if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let fraction = match fraction {
        None => 0,
        Some(f) if (1..=7).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{f:0<7}").parse::<i64>().ok()?
        }
        Some(_) => return None,
    };
    let ticks = (((days * 24 + hours) * 60 + minutes) * 60 + seconds) * TICKS_PER_SECOND + fraction;
    Some(if negative { -ticks } else { ticks })
}

/// A run of 1 to `max` ASCII digits.
fn digits(text: &str, max: usize) -> Option<i64> {
    (!text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// `TimeSpan.ToString("c")`.
fn format_constant(ticks: i64) -> String {
    let negative = ticks < 0;
    let ticks = ticks.unsigned_abs();
    let per_second = TICKS_PER_SECOND.unsigned_abs();
    let fraction = ticks % per_second;
    let total = ticks / per_second;
    let (days, hours, minutes, seconds) = (
        total / 86_400,
        total / 3600 % 24,
        total / 60 % 60,
        total % 60,
    );
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if days > 0 {
        let _ = write!(out, "{days}.");
    }
    let _ = write!(out, "{hours:02}:{minutes:02}:{seconds:02}");
    if fraction > 0 {
        let _ = write!(out, ".{fraction:07}");
    }
    out
}

/// `XmlConvert.ToString(TimeSpan)`: `[-]P[nD][T[nH][nM][n[.f]S]]`, `PT0S`
/// for zero, the fraction's trailing zeros dropped.
fn format_xsd(ticks: i64) -> String {
    let negative = ticks < 0;
    let ticks = ticks.unsigned_abs();
    let per_second = TICKS_PER_SECOND.unsigned_abs();
    let per_day = TICKS_PER_DAY.unsigned_abs();
    let days = ticks / per_day;
    let rest = ticks % per_day;
    let (hours, minutes) = (rest / (3600 * per_second), rest / (60 * per_second) % 60);
    let (seconds, fraction) = (rest / per_second % 60, rest % per_second);
    let mut out = String::from(if negative { "-P" } else { "P" });
    if days != 0 {
        let _ = write!(out, "{days}D");
    }
    if hours != 0 || minutes != 0 || seconds != 0 || fraction != 0 {
        out.push('T');
        if hours != 0 {
            let _ = write!(out, "{hours}H");
        }
        if minutes != 0 {
            let _ = write!(out, "{minutes}M");
        }
        if seconds != 0 || fraction != 0 {
            out.push_str(&seconds.to_string());
            if fraction != 0 {
                // Nanoseconds, nine digits, trailing zeros dropped.
                let nanos = format!("{:09}", fraction * 100);
                out.push('.');
                out.push_str(nanos.trim_end_matches('0'));
            }
            out.push('S');
        }
    }
    if out.ends_with('P') {
        out.push_str("T0S");
    }
    out
}

/// `XmlConvert.ToTimeSpan`'s reading: surrounding whitespace, a sign, `P`,
/// then years, months and days, and after a `T` hours, minutes and seconds
/// (with a fraction), each optional but at least one, in that order. A year
/// is 365 days and a month 30, as `XsdDuration.ToTimeSpan` counts them.
fn xsd_ticks(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut rest = rest.strip_prefix('P')?;
    let (date, time) = match rest.split_once('T') {
        Some((date, time)) => {
            if time.is_empty() {
                return None;
            }
            (date, Some(time))
        }
        None => (rest, None),
    };
    let mut components = 0;
    let mut total: i64 = 0;
    rest = date;
    for (designator, ticks_per_unit) in [
        ('Y', 365 * TICKS_PER_DAY),
        ('M', 30 * TICKS_PER_DAY),
        ('D', TICKS_PER_DAY),
    ] {
        if let Some((value, tail)) = number_before(rest, designator) {
            total = total.checked_add(value.checked_mul(ticks_per_unit)?)?;
            rest = tail;
            components += 1;
        }
    }
    if !rest.is_empty() {
        return None;
    }
    if let Some(time) = time {
        rest = time;
        for (designator, ticks_per_unit) in
            [('H', 3600 * TICKS_PER_SECOND), ('M', 60 * TICKS_PER_SECOND)]
        {
            if let Some((value, tail)) = number_before(rest, designator) {
                total = total.checked_add(value.checked_mul(ticks_per_unit)?)?;
                rest = tail;
                components += 1;
            }
        }
        if let Some((seconds, tail)) = rest.split_once('S') {
            if !tail.is_empty() {
                return None;
            }
            let (whole, fraction) = match seconds.split_once('.') {
                Some((whole, fraction)) => (whole, Some(fraction)),
                None => (seconds, None),
            };
            let whole = unsigned(whole)?;
            total = total.checked_add(whole.checked_mul(TICKS_PER_SECOND)?)?;
            if let Some(fraction) = fraction {
                if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                // Ticks: the first seven digits, the rest dropped.
                let ticks: String = fraction.chars().take(7).collect();
                total = total.checked_add(format!("{ticks:0<7}").parse::<i64>().ok()?)?;
            }
            rest = "";
            components += 1;
        }
        if !rest.is_empty() {
            return None;
        }
    }
    if components == 0 {
        return None;
    }
    Some(if negative { -total } else { total })
}

/// The digits of `text` up to `designator`, and what follows it; `None`
/// when `text` does not start with digits then `designator`.
fn number_before(text: &str, designator: char) -> Option<(i64, &str)> {
    let end = text.find(|c: char| !c.is_ascii_digit())?;
    if end == 0 || !text[end..].starts_with(designator) {
        return None;
    }
    Some((
        text[..end].parse().ok()?,
        &text[end + designator.len_utf8()..],
    ))
}

/// A run of ASCII digits.
fn unsigned(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

#[cfg(test)]
mod tests;
