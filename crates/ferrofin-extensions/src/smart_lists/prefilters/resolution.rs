// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Resolution` rules, bounded below by a minimum video height
//! (`ResolutionPrefilterResolver`). Only lower bounds ride: a maximum height
//! drops an item when any alternate version is taller, while the rule reads
//! the primary version only.

use std::collections::HashSet;

use async_trait::async_trait;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::options::InternalItemsQuery;
use uuid::Uuid;

use super::{PrefilterContext, PrefilterError, RulePrefilterResolver};
use crate::smart_lists::fields::RESOLUTIONS;
use crate::smart_lists::model::{Expression, VIDEO_STREAM_CAPABLE, media_type_kind};

/// `Resolution` rules (`ResolutionPrefilterResolver`).
pub struct ResolutionPrefilterResolver;

#[async_trait]
impl RulePrefilterResolver for ResolutionPrefilterResolver {
    fn name(&self) -> &'static str {
        "ResolutionPrefilterResolver"
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        let Some(library) = &context.library else {
            return Ok(None);
        };
        let media_types = context.media_types.as_deref();
        if expression.member() != "Resolution" || !applies_to_media_types(media_types) {
            return Ok(None);
        }
        let Some(min_height) = try_build_min_height(
            expression.operator.as_deref(),
            expression.target_value.as_deref(),
        ) else {
            return Ok(None);
        };
        let Some(kinds) = media_types.and_then(leaf_video_kinds) else {
            return Ok(None);
        };
        let started = std::time::Instant::now();
        let query = InternalItemsQuery {
            include_item_types: kinds,
            min_height: Some(min_height),
            recursive: true,
            group_by_presentation_unique_key: false,
            ..InternalItemsQuery::default()
        };
        let ids = library.get_item_ids(&query).await?;
        tracing::debug!(
            operator = expression.operator.as_deref().unwrap_or_default(),
            min_height,
            candidates = ids.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "smart lists: resolution prefilter resolved"
        );
        Ok(Some(ids.into_iter().collect()))
    }
}

/// The minimum height a rule implies, or `None` when it has no lower bound
/// (`TryBuildMinHeight`). The bucketer is upper-inclusive, so a bucket
/// starts one above the previous bucket's height; the lowest starts at 1.
#[must_use]
pub fn try_build_min_height(operator: Option<&str>, target: Option<&str>) -> Option<i32> {
    let target = target.unwrap_or_default();
    let (_, _, height) = RESOLUTIONS.iter().find(|(value, _, _)| *value == target)?;
    match operator? {
        "Equal" | "GreaterThanOrEqual" => Some(previous_bucket_height(*height) + 1),
        "GreaterThan" => Some(height + 1),
        _ => None,
    }
}

/// Whether the list holds video leaves only (`AppliesToMediaTypes`): folder
/// kinds have no row height, so a bound would drop them all.
#[must_use]
pub fn applies_to_media_types(media_types: Option<&[String]>) -> bool {
    media_types.is_some_and(|types| {
        !types.is_empty()
            && types
                .iter()
                .all(|t| VIDEO_STREAM_CAPABLE.contains(&t.as_str()))
    })
}

/// `MapToLeafVideoKinds`: the kinds, each once.
fn leaf_video_kinds(media_types: &[String]) -> Option<Vec<BaseItemKind>> {
    let mut kinds = Vec::new();
    for media_type in media_types {
        let kind = media_type_kind(media_type)?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    (!kinds.is_empty()).then_some(kinds)
}

/// The tallest bucket below `target_height`, 0 when none (`PreviousBucketHeight`).
fn previous_bucket_height(target_height: i32) -> i32 {
    RESOLUTIONS
        .iter()
        .map(|(_, _, height)| *height)
        .filter(|height| *height < target_height)
        .max()
        .unwrap_or(0)
        .max(0)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("Equal", "480p", 1)]
    #[case("Equal", "720p", 481)]
    #[case("Equal", "1080p", 721)]
    #[case("Equal", "1440p", 1081)]
    #[case("Equal", "4K", 1441)]
    #[case("Equal", "8K", 2161)]
    #[case("GreaterThan", "480p", 481)]
    #[case("GreaterThan", "720p", 721)]
    #[case("GreaterThan", "1080p", 1081)]
    #[case("GreaterThan", "1440p", 1441)]
    #[case("GreaterThan", "4K", 2161)]
    #[case("GreaterThan", "8K", 4321)]
    #[case("GreaterThanOrEqual", "480p", 1)]
    #[case("GreaterThanOrEqual", "720p", 481)]
    #[case("GreaterThanOrEqual", "1080p", 721)]
    #[case("GreaterThanOrEqual", "1440p", 1081)]
    #[case("GreaterThanOrEqual", "4K", 1441)]
    #[case("GreaterThanOrEqual", "8K", 2161)]
    fn operator_value_maps_to_bucket_min_height(
        #[case] operator: &str,
        #[case] target: &str,
        #[case] expected: i32,
    ) {
        assert_eq!(
            try_build_min_height(Some(operator), Some(target)),
            Some(expected)
        );
    }

    #[rstest]
    #[case("LessThan")]
    #[case("LessThanOrEqual")]
    fn upper_bound_operators_stay_per_item(#[case] operator: &str) {
        for (value, _, _) in RESOLUTIONS {
            assert_eq!(try_build_min_height(Some(operator), Some(value)), None);
        }
    }

    #[rstest]
    #[case("480p")]
    #[case("1080p")]
    #[case("8K")]
    fn not_equal_stays_per_item(#[case] target: &str) {
        assert_eq!(try_build_min_height(Some("NotEqual"), Some(target)), None);
    }

    #[rstest]
    #[case(Some("Contains"))]
    #[case(Some("MatchRegex"))]
    #[case(Some("IsIn"))]
    #[case(Some("equal"))] // ordinal, as the engine's switch
    #[case(Some(""))]
    #[case(None)]
    fn unsupported_operators_stay_per_item(#[case] operator: Option<&str>) {
        assert_eq!(try_build_min_height(operator, Some("1080p")), None);
    }

    #[rstest]
    #[case(Some("1080"))]
    #[case(Some("1080P"))]
    #[case(Some("4k"))]
    #[case(Some("SD"))]
    #[case(Some(""))]
    #[case(None)]
    fn values_the_compiled_rule_rejects_stay_per_item(#[case] target: Option<&str>) {
        assert_eq!(try_build_min_height(Some("Equal"), target), None);
        assert_eq!(try_build_min_height(Some("GreaterThan"), target), None);
    }

    fn csv(types: &str) -> Vec<String> {
        types.split(',').map(str::to_owned).collect()
    }

    #[rstest]
    #[case("Movie")]
    #[case("Episode")]
    #[case("Video")]
    #[case("MusicVideo")]
    #[case("Movie,Episode,Video,MusicVideo")]
    fn leaf_video_pools_apply(#[case] types: &str) {
        assert!(applies_to_media_types(Some(&csv(types))));
    }

    #[rstest]
    #[case("Series")]
    #[case("Season")]
    #[case("MusicAlbum")]
    #[case("Movie,Series")]
    #[case("Episode,Season")]
    #[case("Audio")]
    #[case("Photo")]
    #[case("Book")]
    fn non_leaf_video_pools_skip(#[case] types: &str) {
        assert!(!applies_to_media_types(Some(&csv(types))));
    }

    #[test]
    fn unrestricted_pools_skip() {
        assert!(!applies_to_media_types(None));
        assert!(!applies_to_media_types(Some(&[])));
    }

    #[test]
    fn equal_min_heights_start_one_above_the_previous_bucket() {
        let mut expected = 1;
        for (value, _, height) in RESOLUTIONS {
            assert_eq!(
                try_build_min_height(Some("Equal"), Some(value)),
                Some(expected)
            );
            expected = height + 1;
        }
    }

    #[test]
    fn leaf_video_kinds_are_distinct_kinds() {
        assert_eq!(
            leaf_video_kinds(&csv("Movie,Episode,Movie")),
            Some(vec![BaseItemKind::Movie, BaseItemKind::Episode])
        );
    }
}
