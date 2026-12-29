// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! People rules: the stored names that match, then one item query per name
//! (`PeoplePrefilterResolver`).

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::options::InternalPeopleQuery;
use uuid::Uuid;

use super::{PrefilterContext, PrefilterError, RulePrefilterResolver, try_build_matcher};
use crate::smart_lists::engine::EngineError;
use crate::smart_lists::model::Expression;

/// More matched names than this and the rule is too broad to push down
/// (`MaxMatchedNames`).
pub const MAX_MATCHED_NAMES: usize = 200;

/// The person type each people field reads; `People` (`""`) reads them all
/// (`RoleByField`).
const ROLE_BY_FIELD: &[(&str, &str)] = &[
    ("People", ""),
    ("Actors", "Actor"),
    ("Directors", "Director"),
    ("Composers", "Composer"),
    ("Writers", "Writer"),
    ("GuestStars", "GuestStar"),
    ("Producers", "Producer"),
    ("Conductors", "Conductor"),
    ("Lyricists", "Lyricist"),
    ("Arrangers", "Arranger"),
    ("SoundEngineers", "SoundEngineer"),
    ("Mixers", "Mixer"),
    ("Remixers", "Remixer"),
    ("Creators", "Creator"),
    ("PersonArtists", "Artist"),
    ("PersonAlbumArtists", "AlbumArtist"),
    ("Authors", "Author"),
    ("Illustrators", "Illustrator"),
    ("Pencilers", "Penciler"),
    ("Inkers", "Inker"),
    ("Colorists", "Colorist"),
    ("Letterers", "Letterer"),
    ("CoverArtists", "CoverArtist"),
    ("Editors", "Editor"),
    ("Translators", "Translator"),
];

/// The field's person type, ordinal, `""` for every type; `None` when it is
/// not this resolver's.
fn role_for(field: &str) -> Option<&'static str> {
    ROLE_BY_FIELD
        .iter()
        .find(|(name, _)| *name == field)
        .map(|(_, role)| *role)
}

/// Whether a people rule on `field` can ride (`HandlesField`); `ActorRoles`
/// cannot, role strings are not filterable.
#[must_use]
pub fn handles_field(field: &str) -> bool {
    role_for(field).is_some()
}

/// People rules (`PeoplePrefilterResolver`). It caches the stored names per
/// person type for the life of one build.
#[derive(Default)]
pub struct PeoplePrefilterResolver {
    names_by_role: HashMap<String, Vec<String>>,
}

#[async_trait]
impl RulePrefilterResolver for PeoplePrefilterResolver {
    fn name(&self) -> &'static str {
        "PeoplePrefilterResolver"
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        let (Some(library), Some(role)) = (&context.library, role_for(expression.member())) else {
            return Ok(None);
        };
        let person_types: Vec<String> = if role.is_empty() {
            Vec::new()
        } else {
            vec![role.to_owned()]
        };
        let key = role.to_owned();
        if !self.names_by_role.contains_key(&key) {
            // An ordinal DISTINCT over Name, narrowed by type inside the query,
            // so every stored spelling gets its own byte-exact item query.
            let query = InternalPeopleQuery {
                person_types: person_types.clone(),
                ..InternalPeopleQuery::default()
            };
            let names = library.get_people_names(&query).await?;
            self.names_by_role.insert(key.clone(), names);
        }
        let stored = self.names_by_role.get(&key).map_or(&[][..], Vec::as_slice);
        let Some(matched) = resolve_matching_names(
            stored.iter().map(|n| Some(n.as_str())),
            expression.operator.as_deref(),
            expression.target_value.as_deref(),
        )?
        else {
            tracing::debug!(
                field = expression.member(),
                operator = expression.operator.as_deref().unwrap_or_default(),
                names = stored.len(),
                "smart lists: people rule not pushdownable"
            );
            return Ok(None);
        };
        let started = std::time::Instant::now();
        let mut result = HashSet::new();
        for name in &matched {
            // User-neutral with grouping off: grouping would collapse
            // alternate versions; the user-scoped pool restores visibility.
            let query = InternalItemsQuery {
                person: Some(name.clone()),
                person_types: person_types.clone(),
                group_by_presentation_unique_key: false,
                ..InternalItemsQuery::default()
            };
            result.extend(library.get_item_ids(&query).await?);
        }
        tracing::debug!(
            field = expression.member(),
            operator = expression.operator.as_deref().unwrap_or_default(),
            names = matched.len(),
            items = result.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "smart lists: people prefilter resolved"
        );
        Ok(Some(result))
    }
}

/// The stored names a people rule matches, with the per-item semantics
/// (`ResolveMatchingNames`). `None` when it cannot ride: an operator no
/// name query bounds, a matched whitespace-only name, or more than
/// [`MAX_MATCHED_NAMES`] matches. Null and empty names are skipped.
///
/// # Errors
///
/// The matcher's, as the engine would raise it per item.
pub fn resolve_matching_names<'a>(
    stored: impl IntoIterator<Item = Option<&'a str>>,
    operator: Option<&str>,
    target: Option<&str>,
) -> Result<Option<Vec<String>>, EngineError> {
    let Some(is_match) = try_build_matcher(operator, target) else {
        return Ok(None);
    };
    let mut matched = Vec::new();
    for name in stored.into_iter().flatten() {
        if name.is_empty() || !is_match(name)? {
            continue;
        }
        if name.trim().is_empty() {
            // A whitespace Person clause is dropped by the query (every item
            // returned), and skipping just this name could drop a true match.
            return Ok(None);
        }
        matched.push(name.to_owned());
        if matched.len() > MAX_MATCHED_NAMES {
            return Ok(None);
        }
    }
    Ok(Some(matched))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::smart_lists::fields::FIELDS;

    const DEFAULT_NAMES: [&str; 4] = ["Bob Smith", "bob smith", "Bobby Smith", "Alice Jones"];

    fn resolve(names: &[&str], operator: &str, target: &str) -> Option<Vec<String>> {
        resolve_matching_names(names.iter().map(|n| Some(*n)), Some(operator), Some(target))
            .expect("matcher")
    }

    #[test]
    fn equal_matches_whole_name_case_insensitive() {
        assert_eq!(
            resolve(&DEFAULT_NAMES, "Equal", "BOB SMITH"),
            Some(vec!["Bob Smith".to_owned(), "bob smith".to_owned()])
        );
    }

    #[test]
    fn equal_does_not_substring_match() {
        assert_eq!(resolve(&DEFAULT_NAMES, "Equal", "Bob"), Some(vec![]));
    }

    #[test]
    fn contains_substring_case_insensitive() {
        assert_eq!(
            resolve(&DEFAULT_NAMES, "Contains", "SMITH"),
            Some(vec![
                "Bob Smith".to_owned(),
                "bob smith".to_owned(),
                "Bobby Smith".to_owned()
            ])
        );
    }

    #[test]
    fn contains_no_matches_returns_empty_hard_claim() {
        assert_eq!(resolve(&DEFAULT_NAMES, "Contains", "Zebra"), Some(vec![]));
    }

    #[test]
    fn is_in_semicolon_list_uses_substring_semantics_and_trims() {
        assert_eq!(
            resolve(&DEFAULT_NAMES, "IsIn", " jones ; BOBBY "),
            Some(vec!["Bobby Smith".to_owned(), "Alice Jones".to_owned()])
        );
    }

    #[test]
    fn is_in_empty_or_separator_only_list_matches_nothing() {
        assert_eq!(resolve(&DEFAULT_NAMES, "IsIn", ""), Some(vec![]));
        assert_eq!(resolve(&DEFAULT_NAMES, "IsIn", " ; ; "), Some(vec![]));
    }

    #[test]
    fn match_regex_is_case_sensitive_like_per_item_evaluation() {
        assert_eq!(
            resolve(&DEFAULT_NAMES, "MatchRegex", "^Bob"),
            Some(vec!["Bob Smith".to_owned(), "Bobby Smith".to_owned()])
        );
    }

    #[rstest]
    #[case(".*")]
    #[case("^$")]
    #[case("")]
    #[case("(Bob)?")]
    fn match_regex_pattern_matching_empty_string_never_rides(#[case] pattern: &str) {
        assert_eq!(resolve(&DEFAULT_NAMES, "MatchRegex", pattern), None);
    }

    #[test]
    fn match_regex_invalid_pattern_never_rides() {
        assert_eq!(resolve(&DEFAULT_NAMES, "MatchRegex", "["), None);
    }

    #[rstest]
    #[case("NotEqual")]
    #[case("NotContains")]
    #[case("IsNotIn")]
    #[case("GreaterThan")]
    #[case("SimilarTo")]
    fn negative_and_unknown_operators_never_ride(#[case] operator: &str) {
        assert_eq!(resolve(&DEFAULT_NAMES, operator, "Bob Smith"), None);
    }

    fn numbered(count: usize) -> Vec<String> {
        (1..=count).map(|i| format!("Person {i}")).collect()
    }

    #[test]
    fn matched_names_at_cap_still_ride() {
        let names = numbered(MAX_MATCHED_NAMES);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let matched = resolve(&names, "Contains", "Person").expect("rides");
        assert_eq!(matched.len(), MAX_MATCHED_NAMES);
    }

    #[test]
    fn matched_names_over_cap_never_ride() {
        let names = numbered(MAX_MATCHED_NAMES + 1);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(resolve(&names, "Contains", "Person"), None);
    }

    #[test]
    fn many_stored_names_but_few_matches_still_ride() {
        let mut names = numbered(10_000);
        names.push("Unique Name".to_owned());
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            resolve(&names, "Equal", "unique name"),
            Some(vec!["Unique Name".to_owned()])
        );
    }

    #[test]
    fn null_and_empty_stored_names_are_skipped() {
        let matched = resolve_matching_names(
            [None, Some(""), Some("Bob Smith")],
            Some("Contains"),
            Some("bob"),
        )
        .expect("matcher");
        assert_eq!(matched, Some(vec!["Bob Smith".to_owned()]));
    }

    #[test]
    fn matched_whitespace_only_name_aborts_the_pushdown() {
        assert_eq!(resolve(&[" ", "Bob Smith"], "Contains", " "), None);
    }

    #[test]
    fn unmatched_whitespace_only_name_does_not_abort() {
        assert_eq!(
            resolve(&[" ", "Bob Smith"], "Equal", "Bob Smith"),
            Some(vec!["Bob Smith".to_owned()])
        );
    }

    #[test]
    fn handles_every_registry_people_field_except_actor_roles() {
        for field in FIELDS.iter().filter(|f| f.is_people_field) {
            assert_eq!(
                handles_field(field.name),
                field.name != "ActorRoles",
                "people field '{}'",
                field.name
            );
        }
    }

    #[tokio::test]
    async fn resolve_unhandled_or_unavailable_returns_none() {
        let mut resolver = PeoplePrefilterResolver::default();
        let context = PrefilterContext::new(None);
        for (field, operator) in [
            ("ActorRoles", "Contains"),
            ("Genres", "Equal"),
            ("Directors", "Equal"),
        ] {
            let rule = Expression::new(field, operator, "x");
            assert!(
                resolver
                    .resolve(&rule, &context)
                    .await
                    .expect("resolve")
                    .is_none()
            );
        }
    }
}
