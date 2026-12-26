// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Parent-aware `Tags`, `Genres` and `Studios` rules
//! (`ParentValuesPrefilterResolver`).
//!
//! One value-filtered query over every item type finds the direct matches
//! and the value-carrying containers; a second finds everything under those
//! containers. Extras inherit through their owner, which no ancestor row
//! models: they are exempt where the candidate set is consumed. A matched
//! `CollectionFolder` (a symlinked or virtual library may map to the wrong
//! folder) drops the rule back to per-item evaluation. Negative operators
//! and `MatchRegex` never ride.

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::options::InternalItemsQuery;
use uuid::Uuid;

use super::{
    PrefilterContext, PrefilterError, RulePrefilterResolver, clean_value,
    is_parent_aware_list_expression, match_normalize, row_id,
};
use crate::smart_lists::model::Expression;

/// More matched dump names than this and the rule stays per item
/// (`MaxMatchedNames`).
pub const MAX_MATCHED_NAMES: usize = 200;

/// Parent-aware value rules (`ParentValuesPrefilterResolver`). It caches the
/// name dumps for the life of one build.
#[derive(Default)]
pub struct ParentValuesPrefilterResolver {
    genre_names: Option<Vec<String>>,
    genre_names_attempted: bool,
    studio_names: Option<Vec<String>>,
    studio_names_attempted: bool,
    studio_items: Option<Vec<(Uuid, String)>>,
    studio_items_attempted: bool,
}

/// The value filter a rule pushes.
enum ValueFilter {
    Tags(Vec<String>),
    Genres(Vec<String>),
    StudioIds(Vec<Uuid>),
}

impl ValueFilter {
    fn apply(&self, query: &mut InternalItemsQuery) {
        match self {
            Self::Tags(tags) => query.tags.clone_from(tags),
            Self::Genres(genres) => query.genres.clone_from(genres),
            Self::StudioIds(ids) => query.studio_ids.clone_from(ids),
        }
    }
}

#[async_trait]
impl RulePrefilterResolver for ParentValuesPrefilterResolver {
    fn name(&self) -> &'static str {
        "ParentValuesPrefilterResolver"
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        if context.library.is_none() || !is_parent_aware_list_expression(expression) {
            return Ok(None);
        }
        let Some(target) = expression
            .target_value
            .as_deref()
            .filter(|t| !t.trim().is_empty())
        else {
            return Ok(None);
        };
        let operator = expression.operator.as_deref();
        let filter = match expression.member() {
            "Tags" => resolve_tag_pushdown_values(operator, Some(target)).map(ValueFilter::Tags),
            "Genres" => self.genre_filter(operator, target, context).await?,
            "Studios" => self.studio_filter(operator, target, context).await?,
            _ => None,
        };
        match filter {
            Some(filter) => expand_direct_and_descendants(context, &filter, expression).await,
            None => Ok(None),
        }
    }
}

impl ParentValuesPrefilterResolver {
    async fn genre_filter(
        &mut self,
        operator: Option<&str>,
        target: &str,
        context: &PrefilterContext,
    ) -> Result<Option<ValueFilter>, PrefilterError> {
        if operator == Some("Equal") {
            // The server cleans both sides of the genre filter, so its exact
            // match is a superset of the rule's case-insensitive equality.
            return Ok(Some(ValueFilter::Genres(vec![target.to_owned()])));
        }
        if !self.genre_names_attempted {
            self.genre_names_attempted = true;
            if let Some(items) = &context.items {
                // The plain genre dump leaves out the music item types.
                let mut names = items.get_genre_names().await?;
                names.extend(items.get_music_genre_names().await?);
                self.genre_names = Some(names);
            }
        }
        let Some(names) = &self.genre_names else {
            return Ok(None);
        };
        // Zero matches would be a hard claim resting on the dump's
        // completeness: stay per item.
        Ok(
            resolve_matching_names(names.iter().map(|n| Some(n.as_str())), operator, target)
                .filter(|matched| !matched.is_empty())
                .map(ValueFilter::Genres),
        )
    }

    async fn studio_filter(
        &mut self,
        operator: Option<&str>,
        target: &str,
        context: &PrefilterContext,
    ) -> Result<Option<ValueFilter>, PrefilterError> {
        if !self.studio_names_attempted {
            self.studio_names_attempted = true;
            if let Some(items) = &context.items {
                self.studio_names = Some(items.get_studio_names().await?);
            }
        }
        let Some(item_value_names) = &self.studio_names else {
            return Ok(None);
        };
        if !self.studio_items_attempted {
            self.studio_items_attempted = true;
            if let Some(library) = &context.library {
                // A plain item query: looking a studio up by name would create it.
                let query = InternalItemsQuery {
                    include_item_types: vec![BaseItemKind::Studio],
                    group_by_presentation_unique_key: false,
                    ..InternalItemsQuery::default()
                };
                let rows = library.get_item_list(&query).await?;
                self.studio_items = Some(
                    rows.iter()
                        .filter_map(|row| {
                            let name = row.name.as_deref().filter(|n| !n.is_empty())?;
                            Some((row_id(row)?, name.to_owned()))
                        })
                        .collect(),
                );
            }
        }
        let Some(studio_items) = self.studio_items.as_deref() else {
            return Ok(None);
        };
        Ok(
            resolve_studio_ids(item_value_names, studio_items, operator, target)
                .filter(|ids| !ids.is_empty())
                .map(ValueFilter::StudioIds),
        )
    }
}

/// The values a `Tags` rule pushes, or `None` when it stays per item
/// (`ResolveTagPushdownValues`): `Equal` only, since tags have no name dump
/// to expand a substring against.
#[must_use]
pub fn resolve_tag_pushdown_values(
    operator: Option<&str>,
    target: Option<&str>,
) -> Option<Vec<String>> {
    if operator != Some("Equal") {
        return None;
    }
    let target = target.filter(|t| !t.trim().is_empty())?;
    Some(vec![target.to_owned()])
}

/// The dumped names a rule matches on the [`match_normalize`] form, broader
/// than the per-item semantics because the dump holds one representative
/// per cleaned group (`ResolveMatchingNames`). `None` when it cannot ride:
/// an operator other than `Equal`, `Contains` and `IsIn`, a needle that
/// normalizes to nothing, a matched whitespace-only name, or more than
/// [`MAX_MATCHED_NAMES`] matches.
#[must_use]
pub fn resolve_matching_names<'a>(
    stored: impl IntoIterator<Item = Option<&'a str>>,
    operator: Option<&str>,
    target: &str,
) -> Option<Vec<String>> {
    let is_match: Box<dyn Fn(&str) -> bool> = match operator? {
        "Equal" => {
            let key = match_normalize(target);
            Box::new(move |normalized| normalized == key)
        }
        "Contains" => {
            let needle = match_normalize(target);
            if needle.is_empty() {
                return None;
            }
            Box::new(move |normalized| normalized.contains(needle.as_str()))
        }
        "IsIn" => {
            // The engine's term split: semicolons, trimmed, empties dropped.
            let terms: Vec<String> = target
                .split(';')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(match_normalize)
                .collect();
            // A term that normalizes to nothing still matches raw values per
            // item, so dropping it would under-match.
            if terms.is_empty() || terms.iter().any(String::is_empty) {
                return None;
            }
            Box::new(move |normalized| terms.iter().any(|t| normalized.contains(t.as_str())))
        }
        _ => return None,
    };
    let mut matched = Vec::new();
    for name in stored.into_iter().flatten() {
        if !is_match(&match_normalize(name)) {
            continue;
        }
        if name.trim().is_empty() {
            return None;
        }
        matched.push(name.to_owned());
        if matched.len() > MAX_MATCHED_NAMES {
            return None;
        }
    }
    Some(matched)
}

/// The studio ids a `Studios` rule pushes (`ResolveStudioIds`). Every
/// matching dumped name must have a studio item under the same
/// [`clean_value`] key, the only rows the studio join reaches; one without
/// (the post-scan validator has not created it yet) and no matches at all
/// both keep the rule per item.
#[must_use]
pub fn resolve_studio_ids(
    item_value_names: &[String],
    studio_items: &[(Uuid, String)],
    operator: Option<&str>,
    target: &str,
) -> Option<Vec<Uuid>> {
    let matched = resolve_matching_names(
        item_value_names.iter().map(|n| Some(n.as_str())),
        operator,
        target,
    )
    .filter(|m| !m.is_empty())?;
    let mut ids_by_clean_name: HashMap<String, Vec<Uuid>> = HashMap::new();
    for (id, name) in studio_items {
        if name.is_empty() {
            continue;
        }
        ids_by_clean_name
            .entry(clean_value(name))
            .or_default()
            .push(*id);
    }
    let mut result: Vec<Uuid> = Vec::new();
    for name in &matched {
        let ids = ids_by_clean_name.get(&clean_value(name))?;
        for id in ids {
            if !result.contains(id) {
                result.push(*id);
            }
        }
    }
    Some(result)
}

/// The direct matches and everything under the matched containers
/// (`ExpandDirectAndDescendants`), user-neutral and ungrouped.
async fn expand_direct_and_descendants(
    context: &PrefilterContext,
    filter: &ValueFilter,
    expression: &Expression,
) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
    let Some(library) = &context.library else {
        return Ok(None);
    };
    let started = std::time::Instant::now();
    let mut direct_query = InternalItemsQuery {
        group_by_presentation_unique_key: false,
        ..InternalItemsQuery::default()
    };
    filter.apply(&mut direct_query);
    let direct = library.get_item_ids(&direct_query).await?;
    let mut container_query = InternalItemsQuery {
        group_by_presentation_unique_key: false,
        is_folder: Some(true),
        ..InternalItemsQuery::default()
    };
    filter.apply(&mut container_query);
    let containers = library.get_item_list(&container_query).await?;
    let mut container_ids = Vec::new();
    for container in &containers {
        if BaseItemKind::from_stored_type_name(&container.type_)
            == Some(BaseItemKind::CollectionFolder)
        {
            tracing::debug!(
                field = expression.member(),
                operator = expression.operator.as_deref().unwrap_or_default(),
                "smart lists: parent values rule matched a library folder; the rule stays per item"
            );
            return Ok(None);
        }
        if let Some(id) = row_id(container) {
            container_ids.push(id);
        }
    }
    let direct_count = direct.len();
    let mut result: HashSet<Uuid> = direct.into_iter().collect();
    if !container_ids.is_empty() {
        let descendants_query = InternalItemsQuery {
            group_by_presentation_unique_key: false,
            ancestor_ids: container_ids.clone(),
            ..InternalItemsQuery::default()
        };
        result.extend(library.get_item_ids(&descendants_query).await?);
    }
    tracing::debug!(
        field = expression.member(),
        operator = expression.operator.as_deref().unwrap_or_default(),
        direct = direct_count,
        containers = container_ids.len(),
        candidates = result.len(),
        elapsed_ms = started.elapsed().as_millis(),
        "smart lists: parent values prefilter resolved"
    );
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn matching(stored: &[&str], operator: &str, target: &str) -> Option<Vec<String>> {
        resolve_matching_names(stored.iter().map(|s| Some(*s)), Some(operator), target)
    }

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    #[rstest]
    #[case("Pathé", "pathe")]
    #[case("WARNER", "warner")]
    #[case("Sci-Fi", "sci-fi")]
    fn clean_value_folds_diacritics_and_case_keeps_punctuation(
        #[case] input: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(clean_value(input), expected);
    }

    #[rstest]
    #[case("Sci-Fi ", "scifi")]
    #[case("Warner Bros.", "warnerbros")]
    #[case("Pathé!", "pathe")]
    #[case("Blade Runner 2049", "bladerunner2049")]
    #[case("!!!", "")]
    fn match_normalize_drops_every_non_alphanumeric(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(match_normalize(input), expected);
    }

    #[test]
    fn tags_equal_rides_with_raw_value() {
        assert_eq!(
            resolve_tag_pushdown_values(Some("Equal"), Some("Halloween")),
            Some(owned(&["Halloween"]))
        );
    }

    #[rstest]
    #[case("Contains")]
    #[case("IsIn")]
    #[case("MatchRegex")]
    #[case("NotEqual")]
    #[case("NotContains")]
    #[case("IsNotIn")]
    fn tags_only_equal_rides(#[case] operator: &str) {
        assert_eq!(
            resolve_tag_pushdown_values(Some(operator), Some("Halloween")),
            None
        );
    }

    #[test]
    fn tags_whitespace_value_stays_per_item() {
        assert_eq!(
            resolve_tag_pushdown_values(Some("Equal"), Some("   ")),
            None
        );
    }

    #[test]
    fn equal_matches_diacritic_variant_representative() {
        assert_eq!(
            matching(&["Pathe", "Warner"], "Equal", "Pathé"),
            Some(owned(&["Pathe"]))
        );
    }

    #[test]
    fn equal_matches_punctuation_variant_representative() {
        assert_eq!(
            matching(&["Sci Fi"], "Equal", "Sci-Fi"),
            Some(owned(&["Sci Fi"]))
        );
    }

    #[test]
    fn equal_does_not_substring_match() {
        assert_eq!(
            matching(&["Action", "Action-Packed"], "Equal", "Action"),
            Some(owned(&["Action"]))
        );
    }

    #[test]
    fn equal_no_match_returns_empty_not_none() {
        assert_eq!(matching(&["Action"], "Equal", "Comedy"), Some(vec![]));
    }

    #[test]
    fn contains_substring_on_normalized_form() {
        assert_eq!(
            matching(&["Sci-Fi Thriller", "Drama"], "Contains", "SciFi"),
            Some(owned(&["Sci-Fi Thriller"]))
        );
    }

    #[test]
    fn contains_empty_normalized_needle_stays_per_item() {
        assert_eq!(matching(&["Action"], "Contains", "!!!"), None);
    }

    #[test]
    fn is_in_per_term_substring_semantics() {
        assert_eq!(
            matching(&["Action", "Drama", "Comedy"], "IsIn", "Drama; Com"),
            Some(owned(&["Drama", "Comedy"]))
        );
    }

    #[test]
    fn is_in_all_terms_empty_stays_per_item() {
        assert_eq!(matching(&["Action"], "IsIn", " ; ;!"), None);
    }

    #[test]
    fn is_in_any_empty_normalized_term_stays_per_item() {
        assert_eq!(matching(&["Action", "Drama"], "IsIn", "Drama;!!"), None);
    }

    #[rstest]
    #[case("MatchRegex")]
    #[case("NotEqual")]
    #[case("NotContains")]
    #[case("IsNotIn")]
    fn unsupported_operators_stay_per_item(#[case] operator: &str) {
        assert_eq!(matching(&["Action"], operator, "Action"), None);
    }

    #[test]
    fn matched_whitespace_only_name_aborts_pushdown() {
        assert_eq!(matching(&[" "], "Equal", "!!!"), None);
    }

    #[test]
    fn more_than_max_matched_names_stays_per_item() {
        let stored: Vec<String> = (0..=MAX_MATCHED_NAMES)
            .map(|i| format!("Genre {i}"))
            .collect();
        let result = resolve_matching_names(
            stored.iter().map(|s| Some(s.as_str())),
            Some("Contains"),
            "Genre",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn studios_resolves_ids_when_every_matching_name_is_materialized() {
        let id = Uuid::new_v4();
        let ids = resolve_studio_ids(
            &owned(&["Warner Bros."]),
            &[(id, "Warner Bros.".to_owned())],
            Some("Equal"),
            "warner bros",
        );
        assert_eq!(ids, Some(vec![id]));
    }

    #[test]
    fn studios_diacritic_variant_still_covered_via_clean_value_key() {
        let id = Uuid::new_v4();
        let ids = resolve_studio_ids(
            &owned(&["Pathé"]),
            &[(id, "Pathe".to_owned())],
            Some("Equal"),
            "Pathé",
        );
        assert_eq!(ids, Some(vec![id]));
    }

    #[test]
    fn studios_unmaterialized_matching_name_forces_fallback() {
        let ids = resolve_studio_ids(
            &owned(&["Warner Bros.", "Warhol Films"]),
            &[(Uuid::new_v4(), "Warner Bros.".to_owned())],
            Some("Contains"),
            "War",
        );
        assert_eq!(ids, None);
    }

    #[test]
    fn studios_punctuation_variant_is_not_assumed_covered() {
        let ids = resolve_studio_ids(
            &owned(&["Sci-Fi"]),
            &[(Uuid::new_v4(), "Sci Fi".to_owned())],
            Some("Equal"),
            "Sci-Fi",
        );
        assert_eq!(ids, None);
    }

    #[test]
    fn studios_zero_matches_stays_per_item() {
        let ids = resolve_studio_ids(
            &owned(&["Warner Bros."]),
            &[(Uuid::new_v4(), "Warner Bros.".to_owned())],
            Some("Equal"),
            "Paramount",
        );
        assert_eq!(ids, None);
    }

    #[test]
    fn studios_unions_all_ids_sharing_a_cleaned_name() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let ids = resolve_studio_ids(
            &owned(&["Pathe"]),
            &[(first, "Pathe".to_owned()), (second, "Pathé".to_owned())],
            Some("Equal"),
            "pathe",
        )
        .expect("ids");
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&first));
        assert!(ids.contains(&second));
    }

    #[test]
    fn studios_match_regex_stays_per_item() {
        let ids = resolve_studio_ids(
            &owned(&["Warner Bros."]),
            &[(Uuid::new_v4(), "Warner Bros.".to_owned())],
            Some("MatchRegex"),
            "Warner.*",
        );
        assert_eq!(ids, None);
    }

    #[tokio::test]
    async fn non_parent_aware_rules_are_not_this_resolvers() {
        let mut resolver = ParentValuesPrefilterResolver::default();
        let context = PrefilterContext::new(None);
        let rule = Expression::new("Tags", "Equal", "Halloween");
        assert!(
            resolver
                .resolve(&rule, &context)
                .await
                .expect("resolve")
                .is_none()
        );
    }
}
