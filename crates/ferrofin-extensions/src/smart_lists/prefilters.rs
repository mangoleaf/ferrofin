// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Candidate narrowing before per-item evaluation
//! (`Core/QueryEngine/Prefilters/`).
//!
//! A resolver turns one rule into a superset of the items that can satisfy
//! it, from a library query; `None` means it cannot bound the rule. The
//! [`CandidateSetBuilder`] intersects the bounded rules of a rule set and
//! unions the sets; a set with no bounded rule may match anything, so the
//! whole build is `None`. Every rule still runs per item on the survivors:
//! a prefilter only ever drops items no rule can match.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use fancy_regex::Regex;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, UserManager};
use ferrofin_traits::localization::LocalizationManager;
use ferrofin_traits::persistence::{ItemRepository, MediaStreamRepository};
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::string_extensions::{is_letter_or_digit, lower_invariant, remove_diacritics};
use uuid::Uuid;

use super::engine::{self, EngineError};
use super::model::{Expression, ExpressionSet};
use super::name_formatter::NameAffixes;
use crate::intro_skipper::dotnet_pattern;

pub mod last_episode_air_date;
pub mod next_unwatched;
pub mod parent_values;
pub mod people;
pub mod resolution;
pub mod series_name;
pub mod stream_language;

pub use last_episode_air_date::{LastEpisodeAirDatePrefilterResolver, QueryPlan};
pub use next_unwatched::NextUnwatchedPrefilterResolver;
pub use parent_values::ParentValuesPrefilterResolver;
pub use people::PeoplePrefilterResolver;
pub use resolution::ResolutionPrefilterResolver;
pub use series_name::SeriesNamePrefilterResolver;
pub use stream_language::StreamLanguagePrefilterResolver;

/// Why a resolver could not answer; the builder logs it and leaves the rule
/// to per-item evaluation.
#[derive(Debug, thiserror::Error)]
pub enum PrefilterError {
    /// A library query failed.
    #[error(transparent)]
    Service(#[from] ServiceError),
    /// The rule did not compile or evaluate.
    #[error(transparent)]
    Engine(#[from] EngineError),
}

/// What the resolvers read (`PrefilterContext`). Every source is optional:
/// a resolver whose source is missing bounds nothing.
#[derive(Clone)]
pub struct PrefilterContext {
    /// The library queries.
    pub library: Option<Arc<dyn LibraryManager>>,
    /// The item-value name dumps (genres, studios).
    pub items: Option<Arc<dyn ItemRepository>>,
    /// The stream language dumps.
    pub streams: Option<Arc<dyn MediaStreamRepository>>,
    /// The ISO 639-2 bibliographic-to-terminology mapping.
    pub localization: Option<Arc<dyn LocalizationManager>>,
    /// The list's user.
    pub user: Option<Arc<UserEntity>>,
    /// Other users a rule names.
    pub users: Option<Arc<dyn UserManager>>,
    /// The list's media types.
    pub media_types: Option<Vec<String>>,
    /// The items the list may hold, already scoped to the user.
    pub pool_items: Option<Arc<[BaseItemEntity]>>,
    /// Every series' name, by id.
    pub series_names_by_id: Option<Arc<HashMap<Uuid, String>>>,
    /// The series owning each extra, by the extra's id.
    pub extra_owner_series_ids: Option<Arc<HashMap<Uuid, Uuid>>>,
    /// The configured list name affixes the engine strips.
    pub affixes: Arc<NameAffixes>,
}

impl PrefilterContext {
    /// A context over `library` and nothing else.
    #[must_use]
    pub fn new(library: Option<Arc<dyn LibraryManager>>) -> Self {
        Self {
            library,
            items: None,
            streams: None,
            localization: None,
            user: None,
            users: None,
            media_types: None,
            pool_items: None,
            series_names_by_id: None,
            extra_owner_series_ids: None,
            affixes: Arc::new(NameAffixes::default()),
        }
    }

    /// The list user's id.
    fn user_id(&self) -> Option<Uuid> {
        self.user
            .as_ref()
            .and_then(|user| parse_dotnet_guid(&user.id))
    }
}

/// One rule's candidate resolver (`IRulePrefilterResolver`). It must return
/// a superset of the items that can satisfy the rule, or `None`.
#[async_trait]
pub trait RulePrefilterResolver: Send + Sync {
    /// The resolver's name, for the log.
    fn name(&self) -> &'static str;

    /// Whether it bounds `NotEqual`, `NotContains` and `IsNotIn` too.
    fn supports_negative_operators(&self) -> bool {
        false
    }

    /// The items that can satisfy `expression`; `None` when it cannot
    /// bound it.
    ///
    /// # Errors
    ///
    /// A failed query or rule, which leaves the rule unbounded.
    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError>;
}

fn _assert_object_safe(_: &dyn RulePrefilterResolver) {}

/// The candidate set of a list's rules (`CandidateSetBuilder`).
pub struct CandidateSetBuilder {
    resolvers: Vec<Box<dyn RulePrefilterResolver>>,
}

impl CandidateSetBuilder {
    /// A builder over `resolvers`, consulted in order.
    #[must_use]
    pub fn new(resolvers: Vec<Box<dyn RulePrefilterResolver>>) -> Self {
        Self { resolvers }
    }

    /// The seven resolvers, in upstream's order (`CreateDefault`).
    #[must_use]
    pub fn create_default() -> Self {
        Self::new(vec![
            Box::new(PeoplePrefilterResolver::default()),
            Box::new(SeriesNamePrefilterResolver),
            Box::new(NextUnwatchedPrefilterResolver::default()),
            Box::new(LastEpisodeAirDatePrefilterResolver),
            Box::new(ResolutionPrefilterResolver),
            Box::new(StreamLanguagePrefilterResolver::default()),
            Box::new(ParentValuesPrefilterResolver::default()),
        ])
    }

    /// The union over the sets of each set's intersection of bounded rules;
    /// `None` when a set bounds nothing (`Build`).
    pub async fn build(
        &mut self,
        expression_sets: Option<&[ExpressionSet]>,
        context: &PrefilterContext,
    ) -> Option<HashSet<Uuid>> {
        let sets = expression_sets.filter(|sets| !sets.is_empty())?;
        if self.resolvers.is_empty() {
            return None;
        }
        let started = std::time::Instant::now();
        let mut union: Option<HashSet<Uuid>> = None;
        for set in sets {
            let Some(candidates) = self.set_candidates(set, context).await else {
                tracing::debug!(
                    "smart lists: a rule set has no pushdownable rules; no candidate shrink"
                );
                return None;
            };
            match &mut union {
                None => union = Some(candidates),
                Some(union) => union.extend(candidates),
            }
        }
        if let Some(union) = &union {
            tracing::debug!(
                candidates = union.len(),
                elapsed_ms = started.elapsed().as_millis(),
                "smart lists: prefilter candidate set built"
            );
        }
        union
    }

    async fn set_candidates(
        &mut self,
        set: &ExpressionSet,
        context: &PrefilterContext,
    ) -> Option<HashSet<Uuid>> {
        let expressions = set.expressions.as_ref()?;
        let mut candidates: Option<HashSet<Uuid>> = None;
        for expression in expressions {
            let Some(requires_negative) = eligibility(expression) else {
                continue;
            };
            let Some(rule) = self
                .resolve_rule(expression, requires_negative, context)
                .await
            else {
                continue;
            };
            let current = match candidates {
                None => rule,
                Some(mut current) => {
                    current.retain(|id| rule.contains(id));
                    current
                }
            };
            let empty = current.is_empty();
            candidates = Some(current);
            if empty {
                break;
            }
        }
        candidates
    }

    async fn resolve_rule(
        &mut self,
        expression: &Expression,
        requires_negative: bool,
        context: &PrefilterContext,
    ) -> Option<HashSet<Uuid>> {
        for resolver in &mut self.resolvers {
            if requires_negative && !resolver.supports_negative_operators() {
                continue;
            }
            match resolver.resolve(expression, context).await {
                Ok(Some(result)) => return Some(result),
                Ok(None) => {}
                Err(err) => tracing::warn!(
                    resolver = resolver.name(),
                    field = expression.member(),
                    operator = expression.operator.as_deref().unwrap_or_default(),
                    error = %err,
                    "smart lists: prefilter resolver failed; the rule stays per item"
                ),
            }
        }
        None
    }
}

/// Whether the rule may ride a prefilter, and if so whether it needs a
/// resolver that bounds negative operators (`IsEligible`).
fn eligibility(expression: &Expression) -> Option<bool> {
    let operator = expression.operator.as_deref();
    if operator == Some("MatchRegex")
        && regex_matches_empty_or_is_invalid(expression.target_value.as_deref())
    {
        return None;
    }
    Some(matches!(
        operator,
        Some("NotEqual" | "NotContains" | "IsNotIn")
    ))
}

/// Whether the pattern matches the empty string or does not compile
/// (`PrefilterStringMatcher.RegexMatchesEmptyOrIsInvalid`): such a rule can
/// match an item with no value, which no value query finds.
#[must_use]
pub fn regex_matches_empty_or_is_invalid(pattern: Option<&str>) -> bool {
    let Some(pattern) = pattern else {
        return true;
    };
    Regex::new(&dotnet_pattern(pattern)).map_or(true, |regex| regex.is_match("").unwrap_or(true))
}

/// One stored value against a rule.
pub(crate) type Matcher = Box<dyn Fn(&str) -> Result<bool, EngineError> + Send + Sync>;

/// The per-value test the engine applies to one list element
/// (`PrefilterStringMatcher.TryBuildMatcher`); `None` for an operator no
/// value query can bound.
pub(crate) fn try_build_matcher(operator: Option<&str>, target: Option<&str>) -> Option<Matcher> {
    let target = target.map(str::to_owned);
    match operator? {
        "Equal" => Some(Box::new(move |value| {
            Ok(engine::any_item_equals(
                &[value.to_owned()],
                target.as_deref(),
            ))
        })),
        "Contains" => Some(Box::new(move |value| {
            engine::any_item_contains(&[value.to_owned()], target.as_deref())
        })),
        "IsIn" => Some(Box::new(move |value| {
            Ok(engine::any_item_is_in_list(
                &[value.to_owned()],
                target.as_deref(),
            ))
        })),
        "MatchRegex" => {
            if regex_matches_empty_or_is_invalid(target.as_deref()) {
                return None;
            }
            Some(Box::new(move |value| {
                engine::any_regex_match(&[value.to_owned()], target.as_deref())
            }))
        }
        _ => None,
    }
}

/// `PrefilterValueCleaner.CleanValue`: diacritics removed, lower-cased.
#[must_use]
pub fn clean_value(value: &str) -> String {
    lower_invariant(&remove_diacritics(value))
}

/// `PrefilterValueCleaner.MatchNormalize`: [`clean_value`] with only its
/// letters and digits.
#[must_use]
pub fn match_normalize(value: &str) -> String {
    clean_value(value)
        .chars()
        .filter(|c| is_letter_or_digit(*c))
        .collect()
}

/// Whether the rule reads its ancestors' tags, studios or genres
/// (`SmartList.IsParentAwareListExpression`).
#[must_use]
pub fn is_parent_aware_list_expression(expression: &Expression) -> bool {
    match expression.member() {
        "Tags" => {
            expression.include_parent_tags_effective() || expression.only_parent_tags == Some(true)
        }
        "Studios" => {
            expression.include_parent_studios_effective()
                || expression.only_parent_studios == Some(true)
        }
        "Genres" => {
            expression.include_parent_genres_effective()
                || expression.only_parent_genres == Some(true)
                || expression.only_album_genres == Some(true)
        }
        _ => false,
    }
}

/// Whether the rule reads its ancestors' favorite flag
/// (`SmartList.IsParentAwareFavoriteExpression`).
#[must_use]
pub fn is_parent_aware_favorite_expression(expression: &Expression) -> bool {
    expression.member() == "IsFavorite"
        && (expression.include_parent_favorite == Some(true)
            || expression.only_parent_favorite == Some(true))
}

/// A row's id.
fn row_id(row: &BaseItemEntity) -> Option<Uuid> {
    Uuid::parse_str(&row.id).ok()
}

#[cfg(test)]
mod tests;
