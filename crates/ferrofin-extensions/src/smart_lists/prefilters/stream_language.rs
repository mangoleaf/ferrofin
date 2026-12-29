// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Audio and subtitle language rules: the stored codes that match, then one
//! item query (`StreamLanguagePrefilterResolver`).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use ferrofin_model::entities::MediaStreamType;
use ferrofin_traits::options::InternalItemsQuery;
use uuid::Uuid;

use super::{PrefilterContext, PrefilterError, RulePrefilterResolver, try_build_matcher};
use crate::smart_lists::engine::EngineError;
use crate::smart_lists::model::Expression;

/// Language rules (`StreamLanguagePrefilterResolver`). It caches the stored
/// codes per stream type for the life of one build.
#[derive(Default)]
pub struct StreamLanguagePrefilterResolver {
    dump_by_type: HashMap<MediaStreamType, Option<Vec<String>>>,
}

#[async_trait]
impl RulePrefilterResolver for StreamLanguagePrefilterResolver {
    fn name(&self) -> &'static str {
        "StreamLanguagePrefilterResolver"
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        let is_audio = match expression.member() {
            "AudioLanguages" => true,
            "SubtitleLanguages" => false,
            _ => return Ok(None),
        };
        let Some(library) = &context.library else {
            return Ok(None);
        };
        // The B-to-T step the stream read path applies; matching raw codes
        // without it would under-match.
        let Some(localization) = &context.localization else {
            return Ok(None);
        };
        let stream_type = if is_audio {
            MediaStreamType::Audio
        } else {
            MediaStreamType::Subtitle
        };
        if let Entry::Vacant(slot) = self.dump_by_type.entry(stream_type) {
            let codes = match &context.streams {
                None => None,
                Some(streams) => match streams.get_media_stream_languages(stream_type).await {
                    Ok(codes) => Some(codes),
                    Err(err) => {
                        tracing::debug!(
                            ?stream_type,
                            error = %err,
                            "smart lists: stream language dump failed; the rules stay per item"
                        );
                        None
                    }
                },
            };
            slot.insert(codes);
        }
        let Some(Some(raw_codes)) = self.dump_by_type.get(&stream_type) else {
            return Ok(None);
        };
        let Some(matched) = resolve_matching_raw_codes(
            raw_codes.iter().map(|c| Some(c.as_str())),
            expression.operator.as_deref(),
            expression.target_value.as_deref(),
            &|code| localization.try_get_iso6392_t_from_b(code),
        )?
        else {
            tracing::debug!(
                field = expression.member(),
                operator = expression.operator.as_deref().unwrap_or_default(),
                codes = raw_codes.len(),
                "smart lists: stream language rule not pushdownable"
            );
            return Ok(None);
        };
        if matched.is_empty() {
            // No code can satisfy the rule, so no item can; an empty language
            // list must never reach the query, which would fail open.
            return Ok(Some(HashSet::new()));
        }
        let started = std::time::Instant::now();
        let codes = matched.len();
        let mut query = InternalItemsQuery {
            group_by_presentation_unique_key: false,
            ..InternalItemsQuery::default()
        };
        if is_audio {
            query.audio_languages = matched;
        } else {
            query.subtitle_languages = matched;
        }
        let ids = library.get_item_ids(&query).await?;
        tracing::debug!(
            field = expression.member(),
            operator = expression.operator.as_deref().unwrap_or_default(),
            codes,
            candidates = ids.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "smart lists: stream language prefilter resolved"
        );
        Ok(Some(ids.into_iter().collect()))
    }
}

/// The RAW stored codes whose normalized (ISO 639-2 T) form matches the
/// rule (`ResolveMatchingRawCodes`); `None` when it cannot ride. Null and
/// empty codes are skipped; a code the normalizer cannot map passes raw.
///
/// # Errors
///
/// The matcher's, as the engine would raise it per item.
pub fn resolve_matching_raw_codes<'a>(
    raw_codes: impl IntoIterator<Item = Option<&'a str>>,
    operator: Option<&str>,
    target: Option<&str>,
    normalize: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Vec<String>>, EngineError> {
    let Some(is_match) = try_build_matcher(operator, target) else {
        return Ok(None);
    };
    let mut matched = Vec::new();
    for raw in raw_codes.into_iter().flatten() {
        if raw.is_empty() {
            continue;
        }
        let normalized = normalize(raw).filter(|t| !t.is_empty());
        if is_match(normalized.as_deref().unwrap_or(raw))? {
            matched.push(raw.to_owned());
        }
    }
    Ok(Some(matched))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const DEFAULT_CODES: [&str; 5] = ["ger", "eng", "fre", "und", "deu"];

    fn fake_normalize(raw: &str) -> Option<String> {
        match raw {
            "ger" => Some("deu".to_owned()),
            "fre" => Some("fra".to_owned()),
            _ => None,
        }
    }

    fn resolve(codes: &[&str], operator: &str, target: &str) -> Option<Vec<String>> {
        resolve_matching_raw_codes(
            codes.iter().map(|c| Some(*c)),
            Some(operator),
            Some(target),
            &fake_normalize,
        )
        .expect("matcher")
    }

    #[allow(clippy::unnecessary_wraps)] // compared with the resolver's `Option`
    fn owned(codes: &[&str]) -> Option<Vec<String>> {
        Some(codes.iter().map(|c| (*c).to_owned()).collect())
    }

    #[test]
    fn equal_t_code_matches_both_stored_spellings() {
        assert_eq!(
            resolve(&DEFAULT_CODES, "Equal", "deu"),
            owned(&["ger", "deu"])
        );
    }

    #[test]
    fn equal_b_code_matches_nothing() {
        assert_eq!(resolve(&DEFAULT_CODES, "Equal", "ger"), owned(&[]));
    }

    #[test]
    fn equal_is_case_insensitive() {
        assert_eq!(
            resolve(&DEFAULT_CODES, "Equal", "DEU"),
            owned(&["ger", "deu"])
        );
    }

    #[test]
    fn equal_does_not_substring_match() {
        assert_eq!(resolve(&DEFAULT_CODES, "Equal", "de"), owned(&[]));
    }

    #[test]
    fn equal_unmapped_code_passes_through_raw() {
        assert_eq!(resolve(&DEFAULT_CODES, "Equal", "eng"), owned(&["eng"]));
    }

    #[test]
    fn contains_substring_case_insensitive_against_normalized_form() {
        assert_eq!(
            resolve(&DEFAULT_CODES, "Contains", "DE"),
            owned(&["ger", "deu"])
        );
    }

    #[test]
    fn contains_does_not_match_raw_form_of_mapped_code() {
        assert_eq!(resolve(&DEFAULT_CODES, "Contains", "fre"), owned(&[]));
    }

    #[test]
    fn is_in_semicolon_separated_substrings() {
        assert_eq!(
            resolve(&DEFAULT_CODES, "IsIn", "deu; eng"),
            owned(&["ger", "eng", "deu"])
        );
    }

    #[test]
    fn match_regex_case_sensitive_against_normalized_form() {
        assert_eq!(
            resolve(&DEFAULT_CODES, "MatchRegex", "^de"),
            owned(&["ger", "deu"])
        );
    }

    #[test]
    fn match_regex_case_sensitivity_is_preserved() {
        assert_eq!(resolve(&DEFAULT_CODES, "MatchRegex", "^DE"), owned(&[]));
    }

    #[test]
    fn match_regex_empty_matching_pattern_does_not_ride() {
        assert_eq!(resolve(&DEFAULT_CODES, "MatchRegex", ".*"), None);
    }

    #[test]
    fn match_regex_invalid_pattern_does_not_ride() {
        assert_eq!(resolve(&DEFAULT_CODES, "MatchRegex", "[unclosed"), None);
    }

    #[rstest]
    #[case("NotEqual")]
    #[case("NotContains")]
    #[case("IsNotIn")]
    #[case("GreaterThan")]
    #[case("SomethingUnknown")]
    fn unsupported_operators_do_not_ride(#[case] operator: &str) {
        assert_eq!(resolve(&DEFAULT_CODES, operator, "deu"), None);
    }

    #[test]
    fn null_and_empty_raw_codes_are_skipped() {
        let matched = resolve_matching_raw_codes(
            [None, Some(""), Some("deu")],
            Some("Equal"),
            Some("deu"),
            &fake_normalize,
        )
        .expect("matcher");
        assert_eq!(matched, owned(&["deu"]));
    }

    #[test]
    fn normalizer_returning_true_with_empty_output_falls_back_to_raw_code() {
        let matched =
            resolve_matching_raw_codes([Some("deu")], Some("Equal"), Some("deu"), &|_| {
                Some(String::new())
            })
            .expect("matcher");
        assert_eq!(matched, owned(&["deu"]));
    }

    #[test]
    fn no_match_is_a_hard_empty_claim() {
        assert_eq!(resolve(&DEFAULT_CODES, "Equal", "jpn"), owned(&[]));
    }

    #[tokio::test]
    async fn without_localization_returns_none() {
        let mut resolver = StreamLanguagePrefilterResolver::default();
        let context = PrefilterContext::new(None);
        let rule = Expression::new("AudioLanguages", "Equal", "deu");
        assert!(
            resolver
                .resolve(&rule, &context)
                .await
                .expect("resolve")
                .is_none()
        );
    }
}
