// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `CandidateSetBuilderTests`, transliterated, and the rows the resolver
//! tests build. `Build_NullExpressionEntries_AreSkipped` has no Rust form: a
//! rule list holds no nulls.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use rstest::rstest;
use uuid::Uuid;

use super::*;

fn row(kind: BaseItemKind, name: &str) -> BaseItemEntity {
    BaseItemEntity {
        id: guid_to_db(Uuid::new_v4()),
        type_: kind.stored_type_name().expect("stored type").to_owned(),
        name: Some(name.to_owned()),
        ..BaseItemEntity::default()
    }
}

/// A series row.
pub(super) fn series(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Series, name)
}

/// An episode row, of `show` when given.
pub(super) fn episode(name: &str, show: Option<&BaseItemEntity>) -> BaseItemEntity {
    BaseItemEntity {
        series_id: show.map(|s| s.id.clone()),
        series_name: show.and_then(|s| s.name.clone()),
        ..row(BaseItemKind::Episode, name)
    }
}

/// A movie row.
pub(super) fn movie(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Movie, name)
}

/// The row's id.
pub(super) fn id_of(row: &BaseItemEntity) -> Uuid {
    Uuid::parse_str(&row.id).expect("row id")
}

// ---- The builder over fake resolvers ----

fn context() -> PrefilterContext {
    PrefilterContext::new(None)
}

fn rule(field: &str) -> Expression {
    Expression::new(field, "Equal", "x")
}

fn rule_op(field: &str, operator: &str) -> Expression {
    Expression::new(field, operator, "x")
}

fn set(rules: Vec<Expression>) -> ExpressionSet {
    ExpressionSet::of(rules)
}

/// Field name to the ids it returns, `None` for any other field; counts its
/// calls.
struct FakeResolver {
    by_field: HashMap<&'static str, Vec<Uuid>>,
    negative: bool,
    calls: Arc<AtomicUsize>,
}

impl FakeResolver {
    fn new(by_field: &[(&'static str, &[Uuid])]) -> (Box<Self>, Arc<AtomicUsize>) {
        Self::with_negative(by_field, false)
    }

    fn with_negative(
        by_field: &[(&'static str, &[Uuid])],
        negative: bool,
    ) -> (Box<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = Self {
            by_field: by_field.iter().map(|(f, ids)| (*f, ids.to_vec())).collect(),
            negative,
            calls: Arc::clone(&calls),
        };
        (Box::new(resolver), calls)
    }
}

#[async_trait]
impl RulePrefilterResolver for FakeResolver {
    fn name(&self) -> &'static str {
        "FakeResolver"
    }

    fn supports_negative_operators(&self) -> bool {
        self.negative
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        _context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .by_field
            .get(expression.member())
            .map(|ids| ids.iter().copied().collect()))
    }
}

struct FailingResolver {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl RulePrefilterResolver for FailingResolver {
    fn name(&self) -> &'static str {
        "FailingResolver"
    }

    async fn resolve(
        &mut self,
        _expression: &Expression,
        _context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(PrefilterError::Engine(EngineError::Evaluation(
            "boom".to_owned(),
        )))
    }
}

struct Ids {
    a: Uuid,
    b: Uuid,
    c: Uuid,
    d: Uuid,
}

fn ids() -> Ids {
    Ids {
        a: Uuid::new_v4(),
        b: Uuid::new_v4(),
        c: Uuid::new_v4(),
        d: Uuid::new_v4(),
    }
}

#[allow(clippy::unnecessary_wraps)] // compared with the builder's `Option`
fn hash(ids: &[Uuid]) -> Option<HashSet<Uuid>> {
    Some(ids.iter().copied().collect())
}

async fn build(
    resolvers: Vec<Box<dyn RulePrefilterResolver>>,
    sets: &[ExpressionSet],
) -> Option<HashSet<Uuid>> {
    CandidateSetBuilder::new(resolvers)
        .build(Some(sets), &context())
        .await
}

#[tokio::test]
async fn build_with_no_resolvers_returns_none() {
    assert!(build(vec![], &[set(vec![rule("People")])]).await.is_none());
}

#[tokio::test]
async fn create_default_without_library_manager_returns_none() {
    let sets = [set(vec![rule("People")])];
    let result = CandidateSetBuilder::create_default()
        .build(Some(&sets), &context())
        .await;
    assert!(result.is_none());
}

#[tokio::test]
async fn build_with_none_or_empty_sets_returns_none() {
    let i = ids();
    let (resolver, calls) = FakeResolver::new(&[("People", &[i.a])]);
    let mut builder = CandidateSetBuilder::new(vec![resolver]);
    assert!(builder.build(None, &context()).await.is_none());
    assert!(builder.build(Some(&[]), &context()).await.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn build_single_bounded_rule_returns_its_set() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("People", &[i.a, i.b])]);
    let result = build(vec![resolver], &[set(vec![rule("People")])]).await;
    assert_eq!(result, hash(&[i.a, i.b]));
}

#[tokio::test]
async fn build_and_rules_within_one_set_intersect() {
    let i = ids();
    let (resolver, _) =
        FakeResolver::new(&[("People", &[i.a, i.b, i.c]), ("Genres", &[i.b, i.c, i.d])]);
    let result = build(vec![resolver], &[set(vec![rule("People"), rule("Genres")])]).await;
    assert_eq!(result, hash(&[i.b, i.c]));
}

#[tokio::test]
async fn build_unbounded_rule_in_set_does_not_participate_in_intersection() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("People", &[i.a, i.b])]);
    let result = build(
        vec![resolver],
        &[set(vec![rule("People"), rule("Framerate")])],
    )
    .await;
    assert_eq!(result, hash(&[i.a, i.b]));
}

#[tokio::test]
async fn build_set_with_zero_pushdownable_rules_forces_none_overall() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("People", &[i.a])]);
    let result = build(
        vec![resolver],
        &[set(vec![rule("People")]), set(vec![rule("Framerate")])],
    )
    .await;
    assert!(result.is_none());
}

#[tokio::test]
async fn build_or_sets_union() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("People", &[i.a, i.b]), ("Genres", &[i.c])]);
    let result = build(
        vec![resolver],
        &[set(vec![rule("People")]), set(vec![rule("Genres")])],
    )
    .await;
    assert_eq!(result, hash(&[i.a, i.b, i.c]));
}

#[rstest]
#[case("NotEqual")]
#[case("NotContains")]
#[case("IsNotIn")]
#[tokio::test]
async fn build_negative_operator_never_reaches_resolver_without_opt_in(#[case] operator: &str) {
    let i = ids();
    let (resolver, calls) = FakeResolver::new(&[("People", &[i.a])]);
    let result = build(vec![resolver], &[set(vec![rule_op("People", operator)])]).await;
    assert!(result.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn build_negative_operator_participates_when_resolver_opts_in() {
    let i = ids();
    let (resolver, calls) = FakeResolver::with_negative(&[("SeriesName", &[i.a, i.b])], true);
    let result = build(
        vec![resolver],
        &[set(vec![rule_op("SeriesName", "NotEqual")])],
    )
    .await;
    assert_eq!(result, hash(&[i.a, i.b]));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case(".*")] // matches ""
#[case("a?")] // matches ""
#[case("(")] // invalid
#[tokio::test]
async fn build_match_regex_matching_empty_string_or_invalid_never_rides(#[case] pattern: &str) {
    let i = ids();
    let (resolver, calls) = FakeResolver::new(&[("Name", &[i.a])]);
    let rule = Expression::new("Name", "MatchRegex", pattern);
    let result = build(vec![resolver], &[set(vec![rule])]).await;
    assert!(result.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn build_match_regex_not_matching_empty_string_is_consulted() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("Name", &[i.a])]);
    let rule = Expression::new("Name", "MatchRegex", "abc");
    let result = build(vec![resolver], &[set(vec![rule])]).await;
    assert_eq!(result, hash(&[i.a]));
}

#[tokio::test]
async fn build_empty_intersection_short_circuits_remaining_rules_in_set() {
    let i = ids();
    let (resolver, calls) =
        FakeResolver::new(&[("People", &[i.a]), ("Genres", &[i.b]), ("Studios", &[i.c])]);
    let result = build(
        vec![resolver],
        &[set(vec![rule("People"), rule("Genres"), rule("Studios")])],
    )
    .await;
    assert_eq!(result, Some(HashSet::new()));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn build_empty_set_branch_contributes_nothing_to_union() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[
        ("People", &[i.a]),
        ("Genres", &[i.b]),
        ("Studios", &[i.c, i.d]),
    ]);
    let result = build(
        vec![resolver],
        &[
            set(vec![rule("People"), rule("Genres")]),
            set(vec![rule("Studios")]),
        ],
    )
    .await;
    assert_eq!(result, hash(&[i.c, i.d]));
}

#[tokio::test]
async fn build_all_sets_empty_returns_empty_set_not_none() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("People", &[i.a]), ("Genres", &[i.b])]);
    let result = build(vec![resolver], &[set(vec![rule("People"), rule("Genres")])]).await;
    assert_eq!(result, Some(HashSet::new()));
}

#[tokio::test]
async fn build_first_resolver_with_result_wins() {
    let i = ids();
    let (first, _) = FakeResolver::new(&[("People", &[i.a])]);
    let (second, second_calls) = FakeResolver::new(&[("People", &[i.b])]);
    let result = build(vec![first, second], &[set(vec![rule("People")])]).await;
    assert_eq!(result, hash(&[i.a]));
    assert_eq!(second_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn build_resolver_that_cannot_bound_falls_through_to_next_resolver() {
    let i = ids();
    let (first, _) = FakeResolver::new(&[("Genres", &[i.b])]);
    let (second, _) = FakeResolver::new(&[("People", &[i.a])]);
    let result = build(vec![first, second], &[set(vec![rule("People")])]).await;
    assert_eq!(result, hash(&[i.a]));
}

#[tokio::test]
async fn build_failing_resolver_degrades_to_no_shrink_for_that_rule() {
    let calls = Arc::new(AtomicUsize::new(0));
    let failing = Box::new(FailingResolver {
        calls: Arc::clone(&calls),
    });
    let result = build(vec![failing], &[set(vec![rule("People")])]).await;
    assert!(result.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn build_set_with_no_expressions_list_forces_none_overall() {
    let i = ids();
    let (resolver, _) = FakeResolver::new(&[("People", &[i.a])]);
    let malformed = ExpressionSet {
        expressions: None,
        ..ExpressionSet::default()
    };
    let result = build(vec![resolver], &[set(vec![rule("People")]), malformed]).await;
    assert!(result.is_none());
}

// ---- Ferrofin's own ----

#[rstest]
#[case(None, true)]
#[case(Some("["), true)]
#[case(Some(""), true)]
#[case(Some("^$"), true)]
#[case(Some("^abc"), false)]
#[case(Some(r"\d+"), false)]
fn regex_matches_empty_or_is_invalid_cases(#[case] pattern: Option<&str>, #[case] expected: bool) {
    assert_eq!(regex_matches_empty_or_is_invalid(pattern), expected);
}

#[test]
fn try_build_matcher_rejects_operators_no_value_query_bounds() {
    for operator in ["NotEqual", "NotContains", "IsNotIn", "GreaterThan", "equal"] {
        assert!(
            try_build_matcher(Some(operator), Some("x")).is_none(),
            "{operator}"
        );
    }
    assert!(try_build_matcher(None, Some("x")).is_none());
}

#[test]
fn try_build_matcher_contains_with_no_target_is_the_engines_error() {
    let matcher = try_build_matcher(Some("Contains"), None).expect("matcher");
    assert!(matcher("anything").is_err());
}

#[test]
fn parent_aware_list_expressions() {
    let mut tags = Expression::new("Tags", "Equal", "x");
    assert!(!is_parent_aware_list_expression(&tags));
    tags.include_parent_series_tags = Some(true);
    assert!(is_parent_aware_list_expression(&tags));
    let mut genres = Expression::new("Genres", "Equal", "x");
    genres.only_album_genres = Some(true);
    assert!(is_parent_aware_list_expression(&genres));
    let mut studios = Expression::new("Studios", "Equal", "x");
    studios.only_parent_studios = Some(true);
    assert!(is_parent_aware_list_expression(&studios));
    let mut name = Expression::new("Name", "Equal", "x");
    name.only_parent_tags = Some(true);
    assert!(!is_parent_aware_list_expression(&name));
}

#[test]
fn parent_aware_favorite_expressions() {
    let mut favorite = Expression::new("IsFavorite", "Equal", "true");
    assert!(!is_parent_aware_favorite_expression(&favorite));
    favorite.only_parent_favorite = Some(true);
    assert!(is_parent_aware_favorite_expression(&favorite));
    let mut played = Expression::new("IsPlayed", "Equal", "true");
    played.include_parent_favorite = Some(true);
    assert!(!is_parent_aware_favorite_expression(&played));
}
