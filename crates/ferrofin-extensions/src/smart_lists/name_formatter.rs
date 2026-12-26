// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The Jellyfin list names (`Utilities/NameFormatter.cs`): a smart list's
//! name with the configured prefix and suffix around it, and back.

use ferrofin_util::string_extensions::to_upper_ordinal;

/// Upstream's `DefaultSuffix`.
pub const DEFAULT_SUFFIX: &str = "[Smart]";

/// The configured prefix and suffix (`PlaylistNamePrefix`,
/// `PlaylistNameSuffix`), which upstream's `NameFormatter` reads from the
/// plugin configuration on every call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameAffixes {
    /// Put before the name, with a space.
    pub prefix: String,
    /// Put after the name, with a space.
    pub suffix: String,
}

impl Default for NameAffixes {
    /// No configuration: no prefix, the default suffix.
    fn default() -> Self {
        Self::new("", DEFAULT_SUFFIX)
    }
}

impl NameAffixes {
    /// The affixes `prefix` and `suffix`.
    #[must_use]
    pub fn new(prefix: &str, suffix: &str) -> Self {
        Self {
            prefix: prefix.to_owned(),
            suffix: suffix.to_owned(),
        }
    }

    /// The Jellyfin name of a list named `base_name`
    /// (`FormatPlaylistNameWithSettings`).
    #[must_use]
    pub fn format(&self, base_name: &str) -> String {
        let mut formatted = base_name.to_owned();
        if !self.prefix.is_empty() {
            formatted = format!("{} {formatted}", self.prefix);
        }
        if !self.suffix.is_empty() {
            formatted = format!("{formatted} {}", self.suffix);
        }
        formatted.trim().to_owned()
    }

    /// `formatted_name` without the suffix, then without the prefix, each
    /// with its space when it has one, any case, then trimmed
    /// (`StripPrefixAndSuffixWithSettings`).
    #[must_use]
    pub fn strip(&self, formatted_name: &str) -> String {
        if formatted_name.is_empty() {
            return String::new();
        }
        let mut result = formatted_name;
        if !self.suffix.is_empty() {
            let with_space = format!(" {}", self.suffix);
            if let Some(rest) = strip_suffix_ignore_case(result, &with_space) {
                result = rest;
            } else if let Some(rest) = strip_suffix_ignore_case(result, &self.suffix) {
                result = rest;
            }
        }
        if !self.prefix.is_empty() {
            let with_space = format!("{} ", self.prefix);
            if let Some(rest) = strip_prefix_ignore_case(result, &with_space) {
                result = rest;
            } else if let Some(rest) = strip_prefix_ignore_case(result, &self.prefix) {
                result = rest;
            }
        }
        result.trim().to_owned()
    }
}

/// `text` without `prefix` when it starts with it, `OrdinalIgnoreCase`.
fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut chars = text.char_indices();
    for wanted in prefix.chars() {
        let (_, c) = chars.next()?;
        if to_upper_ordinal(c) != to_upper_ordinal(wanted) {
            return None;
        }
    }
    Some(chars.as_str())
}

/// `text` without `suffix` when it ends with it, `OrdinalIgnoreCase`.
fn strip_suffix_ignore_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let mut chars = text.char_indices();
    for wanted in suffix.chars().rev() {
        let (_, c) = chars.next_back()?;
        if to_upper_ordinal(c) != to_upper_ordinal(wanted) {
            return None;
        }
    }
    Some(chars.as_str())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("My List [Smart]", "", "[Smart]", "My List")]
    #[case("My List [smart]", "", "[Smart]", "My List")]
    #[case("My List[Smart]", "", "[Smart]", "My List")]
    #[case("Pre My List [Smart]", "Pre", "[Smart]", "My List")]
    #[case("PreMy List", "Pre", "", "My List")]
    #[case("My List", "", "", "My List")]
    #[case("", "Pre", "[Smart]", "")]
    #[case("  Padded  ", "", "", "Padded")]
    fn strip(
        #[case] name: &str,
        #[case] prefix: &str,
        #[case] suffix: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(NameAffixes::new(prefix, suffix).strip(name), expected);
    }

    #[rstest]
    #[case("My List", "", "[Smart]", "My List [Smart]")]
    #[case("My List", "Pre", "", "Pre My List")]
    #[case("My List", "", "", "My List")]
    #[case("", "", "[Smart]", "[Smart]")]
    fn format(
        #[case] name: &str,
        #[case] prefix: &str,
        #[case] suffix: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(NameAffixes::new(prefix, suffix).format(name), expected);
    }

    #[test]
    fn default_is_the_default_suffix() {
        assert_eq!(NameAffixes::default(), NameAffixes::new("", "[Smart]"));
    }
}
