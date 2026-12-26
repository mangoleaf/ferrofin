// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `SeriesName` rules, narrowed in memory from the series-name dump and the
//! pool (`SeriesNamePrefilterResolver`).

use std::collections::HashSet;

use async_trait::async_trait;
use uuid::Uuid;

use super::{PrefilterContext, PrefilterError, RulePrefilterResolver, row_id};
use crate::smart_lists::engine::compile_rule;
use crate::smart_lists::factory::{episode_series_id, is_extra};
use crate::smart_lists::model::Expression;
use crate::smart_lists::operand::Operand;

/// `SeriesName` rules (`SeriesNamePrefilterResolver`). Exact by
/// construction: the rule is compiled as the list compiles it and run on an
/// operand carrying only the series name, so its negative operators are an
/// exact complement.
pub struct SeriesNamePrefilterResolver;

#[async_trait]
impl RulePrefilterResolver for SeriesNamePrefilterResolver {
    fn name(&self) -> &'static str {
        "SeriesNamePrefilterResolver"
    }

    fn supports_negative_operators(&self) -> bool {
        true
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        if expression.member() != "SeriesName" {
            return Ok(None);
        }
        let (Some(pool), Some(series_names)) = (&context.pool_items, &context.series_names_by_id)
        else {
            return Ok(None);
        };
        let started = std::time::Instant::now();
        let user_id = context
            .user_id()
            .map_or_default(|id| id.simple().to_string());
        let rule = compile_rule(expression, &user_id, &context.affixes)?;
        let mut probe = Operand::new(String::new());
        let mut matches = |series_name: &str| {
            series_name.clone_into(&mut probe.series_name);
            rule.matches(&probe)
        };
        let mut matching_series = HashSet::new();
        for (id, name) in series_names.iter() {
            if matches(name)? {
                matching_series.insert(*id);
            }
        }
        let matches_empty = matches("")?;
        // A dumped series resolves per item to exactly its cached name; one
        // missing from the dump is unknown and kept for the per-item lookup.
        let series_may_match =
            |id: &Uuid| matching_series.contains(id) || !series_names.contains_key(id);
        let extra_owners = context.extra_owner_series_ids.as_deref();
        let mut result = HashSet::new();
        for row in pool.iter() {
            let Some(id) = row_id(row) else {
                continue;
            };
            let keep = if let Some(series_id) = episode_series_id(row) {
                series_may_match(&series_id)
            } else if is_extra(row) {
                // The owner map decides, as extraction does; an unmapped extra
                // reads "", and without a map every extra is kept.
                match extra_owners {
                    None => true,
                    Some(owners) => owners.get(&id).map_or(matches_empty, series_may_match),
                }
            } else {
                matches_empty
            };
            if keep {
                result.insert(id);
            }
        }
        tracing::debug!(
            operator = expression.operator.as_deref().unwrap_or_default(),
            matched_series = matching_series.len(),
            dumped_series = series_names.len(),
            matches_empty,
            candidates = result.len(),
            pool = pool.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "smart lists: series name prefilter resolved"
        );
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use ferrofin_db::entities::base_items::BaseItemEntity;
    use futures_util::FutureExt;

    use super::*;
    use crate::smart_lists::model::ExpressionSet;
    use crate::smart_lists::prefilters::CandidateSetBuilder;
    use crate::smart_lists::prefilters::tests::{episode, id_of, movie, series};

    fn context(
        pool: Option<Vec<BaseItemEntity>>,
        dump: Option<HashMap<Uuid, String>>,
        extras: Option<HashMap<Uuid, Uuid>>,
    ) -> PrefilterContext {
        PrefilterContext {
            pool_items: pool.map(Arc::from),
            series_names_by_id: dump.map(Arc::new),
            extra_owner_series_ids: extras.map(Arc::new),
            ..PrefilterContext::new(None)
        }
    }

    fn rule(operator: &str, value: &str) -> Expression {
        Expression::new("SeriesName", operator, value)
    }

    fn resolve(
        rule: &Expression,
        pool: Option<Vec<BaseItemEntity>>,
        dump: Option<HashMap<Uuid, String>>,
        extras: Option<HashMap<Uuid, Uuid>>,
    ) -> Option<HashSet<Uuid>> {
        let context = context(pool, dump, extras);
        // The resolver reads only memory, so its future is ready at once.
        SeriesNamePrefilterResolver
            .resolve(rule, &context)
            .now_or_never()
            .expect("ready")
            .expect("resolve")
    }

    fn show_with_episode(name: &str) -> (BaseItemEntity, BaseItemEntity) {
        let show = series(name);
        let ep = episode(name, Some(&show));
        (show, ep)
    }

    #[allow(clippy::unnecessary_wraps)] // compared with the resolver's `Option`
    fn dump(series: &[&BaseItemEntity]) -> Option<HashMap<Uuid, String>> {
        Some(
            series
                .iter()
                .map(|s| (id_of(s), s.name.clone().unwrap_or_default()))
                .collect(),
        )
    }

    #[allow(clippy::unnecessary_wraps)] // compared with the resolver's `Option`
    fn ids(rows: &[&BaseItemEntity]) -> Option<HashSet<Uuid>> {
        Some(rows.iter().map(|r| id_of(r)).collect())
    }

    fn extra(name: &str) -> BaseItemEntity {
        let mut row = movie(name);
        row.extra_type = Some(3); // BehindTheScenes
        row
    }

    #[test]
    fn non_series_name_field_returns_none() {
        let (show, ep) = show_with_episode("Breaking Bad");
        let result = resolve(
            &Expression::new("Name", "Equal", "x"),
            Some(vec![ep]),
            dump(&[&show]),
            None,
        );
        assert!(result.is_none());
    }

    #[test]
    fn without_dump_returns_none() {
        let (_, ep) = show_with_episode("Breaking Bad");
        assert!(resolve(&rule("Equal", "Breaking Bad"), Some(vec![ep]), None, None).is_none());
    }

    #[test]
    fn without_pool_returns_none() {
        let (show, _) = show_with_episode("Breaking Bad");
        assert!(resolve(&rule("Equal", "Breaking Bad"), None, dump(&[&show]), None).is_none());
    }

    #[test]
    fn equal_keeps_only_episodes_of_matching_series_case_insensitive() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let heat = movie("Heat");
        let result = resolve(
            &rule("Equal", "BREAKING BAD"),
            Some(vec![ep_bb.clone(), ep_wire, heat]),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(result, ids(&[&ep_bb]));
    }

    #[test]
    fn equal_nothing_matches_returns_empty_set_as_hard_claim() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let result = resolve(
            &rule("Equal", "Nonexistent"),
            Some(vec![ep_bb]),
            dump(&[&bb]),
            None,
        );
        assert_eq!(result, Some(HashSet::new()));
    }

    #[test]
    fn episode_of_series_missing_from_dump_is_always_kept() {
        let (_, ep_unknown) = show_with_episode("Ghost Show");
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let result = resolve(
            &rule("Equal", "Breaking Bad"),
            Some(vec![ep_bb.clone(), ep_unknown.clone()]),
            dump(&[&bb]),
            None,
        );
        assert_eq!(result, ids(&[&ep_bb, &ep_unknown]));
    }

    #[test]
    fn not_equal_is_exact_complement_including_seriesless_items() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let heat = movie("Heat");
        let ep_no_series = episode("Orphan", None);
        let result = resolve(
            &rule("NotEqual", "Breaking Bad"),
            Some(vec![
                ep_bb,
                ep_wire.clone(),
                heat.clone(),
                bb.clone(),
                ep_no_series.clone(),
            ]),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(result, ids(&[&ep_wire, &heat, &bb, &ep_no_series]));
    }

    #[test]
    fn seriesless_are_dropped_when_rule_does_not_match_empty() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let result = resolve(
            &rule("Contains", "Breaking"),
            Some(vec![ep_bb.clone(), movie("Heat"), episode("Orphan", None)]),
            dump(&[&bb]),
            None,
        );
        assert_eq!(result, ids(&[&ep_bb]));
    }

    #[test]
    fn extra_mapped_to_matching_owner_is_kept_and_to_non_matching_owner_is_dropped() {
        let (bb, _) = show_with_episode("Breaking Bad");
        let (wire, _) = show_with_episode("The Wire");
        let extra_of_bb = extra("Making Of BB");
        let extra_of_wire = extra("Making Of Wire");
        let extras = HashMap::from([
            (id_of(&extra_of_bb), id_of(&bb)),
            (id_of(&extra_of_wire), id_of(&wire)),
        ]);
        let result = resolve(
            &rule("Equal", "Breaking Bad"),
            Some(vec![extra_of_bb.clone(), extra_of_wire]),
            dump(&[&bb, &wire]),
            Some(extras),
        );
        assert_eq!(result, ids(&[&extra_of_bb]));
    }

    #[test]
    fn extra_mapped_to_owner_missing_from_dump_is_always_kept() {
        let (bb, _) = show_with_episode("Breaking Bad");
        let making_of = extra("Making Of");
        let extras = HashMap::from([(id_of(&making_of), Uuid::new_v4())]);
        let result = resolve(
            &rule("Equal", "Nonexistent"),
            Some(vec![making_of.clone()]),
            dump(&[&bb]),
            Some(extras),
        );
        assert_eq!(result, ids(&[&making_of]));
    }

    #[test]
    fn extra_unmapped_follows_empty_string_semantics() {
        let (bb, _) = show_with_episode("Breaking Bad");
        let making_of = extra("Making Of");
        let equal = resolve(
            &rule("Equal", "Breaking Bad"),
            Some(vec![making_of.clone()]),
            dump(&[&bb]),
            Some(HashMap::new()),
        );
        assert_eq!(equal, Some(HashSet::new()));
        let not_equal = resolve(
            &rule("NotEqual", "Breaking Bad"),
            Some(vec![making_of.clone()]),
            dump(&[&bb]),
            Some(HashMap::new()),
        );
        assert_eq!(not_equal, ids(&[&making_of]));
    }

    #[test]
    fn extra_without_owner_map_is_always_kept() {
        let (bb, _) = show_with_episode("Breaking Bad");
        let making_of = extra("Making Of");
        let result = resolve(
            &rule("Equal", "Nonexistent"),
            Some(vec![making_of.clone()]),
            dump(&[&bb]),
            None,
        );
        assert_eq!(result, ids(&[&making_of]));
    }

    #[test]
    fn episode_that_is_also_an_extra_resolves_via_series_id_mirroring_extraction_order() {
        let (bb, mut ep_bb) = show_with_episode("Breaking Bad");
        let (wire, _) = show_with_episode("The Wire");
        ep_bb.extra_type = Some(2); // Trailer
        let extras = HashMap::from([(id_of(&ep_bb), id_of(&wire))]);
        let bb_rule = resolve(
            &rule("Equal", "Breaking Bad"),
            Some(vec![ep_bb.clone()]),
            dump(&[&bb, &wire]),
            Some(extras.clone()),
        );
        assert_eq!(bb_rule, ids(&[&ep_bb]));
        let wire_rule = resolve(
            &rule("Equal", "The Wire"),
            Some(vec![ep_bb]),
            dump(&[&bb, &wire]),
            Some(extras),
        );
        assert_eq!(wire_rule, Some(HashSet::new()));
    }

    #[test]
    fn contains_is_case_insensitive_substring() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let result = resolve(
            &rule("Contains", "WIRE"),
            Some(vec![ep_bb, ep_wire.clone()]),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(result, ids(&[&ep_wire]));
    }

    #[test]
    fn is_in_is_substring_match_against_semicolon_list() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let result = resolve(
            &rule("IsIn", "wire;sopranos"),
            Some(vec![ep_bb, ep_wire.clone()]),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(result, ids(&[&ep_wire]));
    }

    #[test]
    fn is_not_in_keeps_non_matching_episodes_and_seriesless_items() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let heat = movie("Heat");
        let result = resolve(
            &rule("IsNotIn", "wire"),
            Some(vec![ep_bb.clone(), ep_wire, heat.clone()]),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(result, ids(&[&ep_bb, &heat]));
    }

    #[test]
    fn match_regex_is_case_sensitive() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let pool = vec![ep_bb, ep_wire.clone()];
        let upper = resolve(
            &rule("MatchRegex", "^The"),
            Some(pool.clone()),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(upper, ids(&[&ep_wire]));
        let lower = resolve(
            &rule("MatchRegex", "^the"),
            Some(pool),
            dump(&[&bb, &wire]),
            None,
        );
        assert_eq!(lower, Some(HashSet::new()));
    }

    #[tokio::test]
    async fn create_default_negative_series_name_rule_narrows() {
        let (bb, ep_bb) = show_with_episode("Breaking Bad");
        let (wire, ep_wire) = show_with_episode("The Wire");
        let sets = [ExpressionSet::of(vec![rule("NotEqual", "Breaking Bad")])];
        let result = CandidateSetBuilder::create_default()
            .build(
                Some(&sets),
                &context(
                    Some(vec![ep_bb, ep_wire.clone()]),
                    dump(&[&bb, &wire]),
                    None,
                ),
            )
            .await;
        assert_eq!(result, ids(&[&ep_wire]));
    }

    #[tokio::test]
    async fn create_default_series_name_rule_without_dump_no_shrink() {
        let (_, ep_bb) = show_with_episode("Breaking Bad");
        let sets = [ExpressionSet::of(vec![rule("Equal", "Breaking Bad")])];
        let result = CandidateSetBuilder::create_default()
            .build(Some(&sets), &context(Some(vec![ep_bb]), None, None))
            .await;
        assert!(result.is_none());
    }
}
