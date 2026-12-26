// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! "Is the next unwatched episode" rules, bounded by the user's unplayed
//! episodes (`NextUnwatchedPrefilterResolver`).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use uuid::Uuid;

use super::{PrefilterContext, PrefilterError, RulePrefilterResolver};
use crate::smart_lists::engine::validate_and_parse_boolean_value;
use crate::smart_lists::model::Expression;

/// `NextUnwatched` rules (`NextUnwatchedPrefilterResolver`). It caches each
/// user's unplayed episodes for the life of one build.
#[derive(Default)]
pub struct NextUnwatchedPrefilterResolver {
    unplayed_episode_ids_by_user: HashMap<Uuid, Vec<Uuid>>,
}

#[async_trait]
impl RulePrefilterResolver for NextUnwatchedPrefilterResolver {
    fn name(&self) -> &'static str {
        "NextUnwatchedPrefilterResolver"
    }

    fn supports_negative_operators(&self) -> bool {
        true
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        let Some(library) = &context.library else {
            return Ok(None);
        };
        if expression.member() != "NextUnwatched"
            || !rides_prefilter(
                expression.operator.as_deref(),
                expression.target_value.as_deref(),
            )
        {
            return Ok(None);
        }
        let Some((user_id, user)) = resolve_target_user(expression, context).await? else {
            return Ok(None);
        };
        if let Entry::Vacant(slot) = self.unplayed_episode_ids_by_user.entry(user_id) {
            let started = std::time::Instant::now();
            // The user-scoped IsPlayed query is the one mandated exception to
            // user-neutral candidate queries.
            let mut query = InternalItemsQuery::default();
            query.set_user(user);
            query.include_item_types = vec![BaseItemKind::Episode];
            query.is_played = Some(false);
            query.recursive = true;
            query.group_by_presentation_unique_key = false;
            let ids = library.get_item_ids(&query).await?;
            tracing::debug!(
                %user_id,
                episodes = ids.len(),
                elapsed_ms = started.elapsed().as_millis(),
                "smart lists: next unwatched prefilter loaded the unplayed episodes"
            );
            return Ok(Some(slot.insert(ids).iter().copied().collect()));
        }
        Ok(self
            .unplayed_episode_ids_by_user
            .get(&user_id)
            .map(|ids| ids.iter().copied().collect()))
    }
}

/// Whether the rule means "is the next unwatched episode": `Equal true` or
/// `NotEqual false`, the value parsed as the compiled rule parses it
/// (`RidesPrefilter`). The complement matches every non-episode, which no
/// episode set bounds.
#[must_use]
pub fn rides_prefilter(operator: Option<&str>, target: Option<&str>) -> bool {
    let is_equal = operator == Some("Equal");
    if !is_equal && operator != Some("NotEqual") {
        return false;
    }
    if target.is_none_or(|t| t.trim().is_empty()) {
        return false;
    }
    validate_and_parse_boolean_value(target, "NextUnwatched").is_ok_and(|value| is_equal == value)
}

/// The rule's user: the list's when it names none, else the one it names
/// (`ResolveTargetUser`).
async fn resolve_target_user(
    expression: &Expression,
    context: &PrefilterContext,
) -> Result<Option<(Uuid, Arc<UserEntity>)>, PrefilterError> {
    let list_user = context
        .user
        .as_ref()
        .and_then(|user| Some((context.user_id()?, Arc::clone(user))));
    let Some(named) = expression.user_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(list_user);
    };
    let Some(named) = parse_dotnet_guid(named) else {
        return Ok(None);
    };
    if let Some((id, user)) = &list_user
        && *id == named
    {
        return Ok(Some((*id, Arc::clone(user))));
    }
    let Some(users) = &context.users else {
        return Ok(None);
    };
    Ok(users
        .get_user_by_id(named)
        .await?
        .map(|user| (named, Arc::new(user))))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("Equal", "true")]
    #[case("Equal", "True")]
    #[case("Equal", "TRUE")]
    #[case("Equal", " true ")]
    #[case("Equal", "\"true\"")]
    #[case("Equal", "'true'")]
    #[case("NotEqual", "false")]
    #[case("NotEqual", "False")]
    #[case("NotEqual", " \"false\" ")]
    fn equal_true_and_not_equal_false_ride(#[case] operator: &str, #[case] target: &str) {
        assert!(rides_prefilter(Some(operator), Some(target)));
    }

    #[rstest]
    #[case("Equal", "false")]
    #[case("Equal", "False")]
    #[case("Equal", "\"false\"")]
    #[case("NotEqual", "true")]
    #[case("NotEqual", "True")]
    #[case("NotEqual", "'true'")]
    fn complement_combinations_stay_per_item(#[case] operator: &str, #[case] target: &str) {
        assert!(!rides_prefilter(Some(operator), Some(target)));
    }

    #[rstest]
    #[case(Some("Contains"))]
    #[case(Some("IsIn"))]
    #[case(Some("GreaterThan"))]
    #[case(Some("MatchRegex"))]
    #[case(Some("equal"))] // ordinal, as the engine's switch
    #[case(Some(""))]
    #[case(None)]
    fn unsupported_operators_stay_per_item(#[case] operator: Option<&str>) {
        assert!(!rides_prefilter(operator, Some("true")));
    }

    #[rstest]
    #[case(Some("yes"))]
    #[case(Some("1"))]
    #[case(Some("truthy"))]
    #[case(Some(""))]
    #[case(Some("   "))]
    #[case(None)]
    fn unparsable_values_stay_per_item(#[case] target: Option<&str>) {
        assert!(!rides_prefilter(Some("Equal"), target));
        assert!(!rides_prefilter(Some("NotEqual"), target));
    }
}
