// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `LastEpisodeAirDate` rules: the series with an episode in a date range,
//! or the pool's other series (`LastEpisodeAirDatePrefilterResolver`).

use std::collections::HashSet;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Months, TimeDelta, Timelike, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use uuid::Uuid;

use super::{PrefilterContext, PrefilterError, RulePrefilterResolver, row_id};
use crate::smart_lists::engine::{parse_date, parse_int};
use crate::smart_lists::model::Expression;

/// More episodes in the range than this and the rule stays per item
/// (`MaxEpisodeResults`).
pub const MAX_EPISODE_RESULTS: i32 = 50_000;

/// The `OlderThan` complement's allowance for the cutoff moving while the
/// list evaluates (`OlderThanComplementMargin`).
pub const OLDER_THAN_COMPLEMENT_MARGIN: TimeDelta = TimeDelta::days(1);

/// The episode query a rule rides on (`QueryPlan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryPlan {
    /// The earliest premiere date.
    pub min_premiere_date: DateTime<Utc>,
    /// The latest premiere date, when bounded.
    pub max_premiere_date: Option<DateTime<Utc>>,
    /// Whether the candidates are the pool's series WITHOUT an episode in
    /// the range.
    pub is_complement: bool,
}

/// `LastEpisodeAirDate` rules (`LastEpisodeAirDatePrefilterResolver`).
pub struct LastEpisodeAirDatePrefilterResolver;

#[async_trait]
impl RulePrefilterResolver for LastEpisodeAirDatePrefilterResolver {
    fn name(&self) -> &'static str {
        "LastEpisodeAirDatePrefilterResolver"
    }

    async fn resolve(
        &mut self,
        expression: &Expression,
        context: &PrefilterContext,
    ) -> Result<Option<HashSet<Uuid>>, PrefilterError> {
        let Some(library) = &context.library else {
            return Ok(None);
        };
        if expression.member() != "LastEpisodeAirDate" {
            return Ok(None);
        }
        let Some(plan) = try_build_plan(
            expression.operator.as_deref(),
            expression.target_value.as_deref(),
            expression.include_unknown_dates,
            Utc::now(),
        ) else {
            return Ok(None);
        };
        // The complement is exact only over a known series universe.
        let pool = context.pool_items.as_deref();
        if plan.is_complement && pool.is_none() {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Episode],
            min_premiere_date: Some(plan.min_premiere_date),
            max_premiere_date: plan.max_premiere_date,
            is_virtual_item: Some(false),
            recursive: true,
            group_by_presentation_unique_key: false,
            ..InternalItemsQuery::default()
        };
        let count = library.get_count(&query).await?;
        if count > MAX_EPISODE_RESULTS {
            tracing::debug!(
                operator = expression.operator.as_deref().unwrap_or_default(),
                episodes = count,
                cap = MAX_EPISODE_RESULTS,
                "smart lists: last episode air date range too large; the rule stays per item"
            );
            return Ok(None);
        }
        let episodes = library.get_item_list(&query).await?;
        let in_range = map_to_series_ids(&episodes, Some(library.as_ref())).await?;
        let result = match pool {
            Some(pool) if plan.is_complement => complement_over_pool_series(pool, &in_range),
            _ => in_range.clone(),
        };
        tracing::debug!(
            operator = expression.operator.as_deref().unwrap_or_default(),
            episodes = episodes.len(),
            series = in_range.len(),
            candidates = result.len(),
            complement = plan.is_complement,
            elapsed_ms = started.elapsed().as_millis(),
            "smart lists: last episode air date prefilter resolved"
        );
        Ok(Some(result))
    }
}

/// The episode query for a rule, or `None` when it cannot ride
/// (`TryBuildPlan`): `After` and `NewerThan` directly, `Before` and
/// `OlderThan` as the complement, `Equal` as a day window. With unknown
/// dates included every dateless item matches, which no range bounds.
#[must_use]
pub fn try_build_plan(
    operator: Option<&str>,
    target: Option<&str>,
    include_unknown_dates: Option<bool>,
    utc_now: DateTime<Utc>,
) -> Option<QueryPlan> {
    if include_unknown_dates == Some(true) {
        return None;
    }
    let plan = |min, max, is_complement| QueryPlan {
        min_premiere_date: min,
        max_premiere_date: max,
        is_complement,
    };
    match operator? {
        "After" => Some(plan(absolute_date(target)?, None, false)),
        // Floored to whole seconds: the per-item comparison floors both sides
        // to unix seconds.
        "NewerThan" => Some(plan(
            floor_to_whole_seconds(relative_cutoff(target, utc_now)?),
            None,
            false,
        )),
        "Before" => Some(plan(absolute_date(target)?, None, true)),
        "OlderThan" => Some(plan(
            floor_to_whole_seconds(
                relative_cutoff(target, utc_now)?
                    .checked_add_signed(OLDER_THAN_COMPLEMENT_MARGIN)?,
            ),
            None,
            true,
        )),
        "Equal" => {
            let day = absolute_date(target)?;
            Some(plan(day, Some(day + TimeDelta::days(1)), false))
        }
        // NotEqual and Weekday need the actual latest date.
        _ => None,
    }
}

/// The distinct series of the episodes (`MapToSeriesIds`): the episode's
/// series, else the first `Series` among its parents (`FindSeriesId`).
///
/// # Errors
///
/// A failed parent lookup.
pub async fn map_to_series_ids(
    episodes: &[BaseItemEntity],
    library: Option<&dyn LibraryManager>,
) -> Result<HashSet<Uuid>, PrefilterError> {
    let mut result = HashSet::new();
    for row in episodes {
        if BaseItemKind::from_stored_type_name(&row.type_) != Some(BaseItemKind::Episode) {
            continue;
        }
        let series_id = match guid(row.series_id.as_deref()) {
            Some(id) => Some(id),
            None => find_series_id(row, library).await?,
        };
        if let Some(id) = series_id {
            result.insert(id);
        }
    }
    Ok(result)
}

/// The first `Series` up the parent chain (`FindParent<Series>`).
async fn find_series_id(
    row: &BaseItemEntity,
    library: Option<&dyn LibraryManager>,
) -> Result<Option<Uuid>, PrefilterError> {
    let Some(library) = library else {
        return Ok(None);
    };
    let mut seen = HashSet::new();
    let mut parent = guid(row.parent_id.as_deref());
    while let Some(id) = parent {
        if !seen.insert(id) {
            break;
        }
        let Some(item) = library.get_item_by_id(id).await? else {
            break;
        };
        if BaseItemKind::from_stored_type_name(&item.type_) == Some(BaseItemKind::Series) {
            return Ok(Some(id));
        }
        parent = guid(item.parent_id.as_deref());
    }
    Ok(None)
}

/// The pool's series outside `excluded` (`ComplementOverPoolSeries`).
#[must_use]
pub fn complement_over_pool_series<S: std::hash::BuildHasher>(
    pool: &[BaseItemEntity],
    excluded: &HashSet<Uuid, S>,
) -> HashSet<Uuid> {
    pool.iter()
        .filter(|row| BaseItemKind::from_stored_type_name(&row.type_) == Some(BaseItemKind::Series))
        .filter_map(row_id)
        .filter(|id| !excluded.contains(id))
        .collect()
}

/// A non-empty GUID.
fn guid(value: Option<&str>) -> Option<Uuid> {
    value.and_then(parse_dotnet_guid).filter(|id| !id.is_nil())
}

/// `TryParseAbsoluteDate`: strict `yyyy-MM-dd`, midnight UTC.
fn absolute_date(target: Option<&str>) -> Option<DateTime<Utc>> {
    Some(parse_date(target?)?.and_hms_opt(0, 0, 0)?.and_utc())
}

/// `TryComputeRelativeCutoff`: `number:unit` back from `utc_now`; `None`
/// where .NET's date arithmetic leaves its range.
fn relative_cutoff(target: Option<&str>, utc_now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let target = target.unwrap_or_default();
    let mut parts = target.split(':');
    let (Some(count), Some(unit), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    let count = parse_int(count).filter(|n| *n >= 0)?;
    let cutoff = match unit.to_lowercase().as_str() {
        "hours" => utc_now.checked_sub_signed(TimeDelta::try_hours(i64::from(count))?),
        "days" => utc_now.checked_sub_signed(TimeDelta::try_days(i64::from(count))?),
        // In double arithmetic: no int overflow into a future cutoff.
        "weeks" => utc_now.checked_sub_signed(TimeDelta::try_days(i64::from(count) * 7)?),
        "months" if count <= 120_000 => {
            utc_now.checked_sub_months(Months::new(count.unsigned_abs()))
        }
        "years" if count <= 10_000 => {
            utc_now.checked_sub_months(Months::new(count.unsigned_abs() * 12))
        }
        _ => None,
    }?;
    (1..=9999).contains(&cutoff.year()).then_some(cutoff)
}

/// `FloorToWholeSeconds`.
fn floor_to_whole_seconds(value: DateTime<Utc>) -> DateTime<Utc> {
    value.with_nanosecond(0).unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rstest::rstest;

    use super::*;
    use crate::smart_lists::prefilters::tests::{episode, id_of, movie, series};

    fn fixed_utc_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 16, 10, 30, 45)
            .single()
            .expect("date")
            + TimeDelta::milliseconds(500)
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .expect("date")
    }

    #[rstest]
    #[case("After", "2024-06-15")]
    #[case("NewerThan", "3:days")]
    #[case("Before", "2024-06-15")]
    #[case("OlderThan", "2:years")]
    #[case("Equal", "2024-06-15")]
    fn include_unknown_dates_disables_every_operator(#[case] operator: &str, #[case] target: &str) {
        assert!(
            try_build_plan(Some(operator), Some(target), Some(true), fixed_utc_now()).is_none()
        );
    }

    #[rstest]
    #[case(None)]
    #[case(Some(false))]
    fn default_unknown_dates_rides(#[case] include_unknown_dates: Option<bool>) {
        assert!(
            try_build_plan(
                Some("After"),
                Some("2024-06-15"),
                include_unknown_dates,
                fixed_utc_now()
            )
            .is_some()
        );
    }

    #[test]
    fn after_maps_to_direct_lower_bound() {
        let plan = try_build_plan(Some("After"), Some("2024-06-15"), None, fixed_utc_now());
        assert_eq!(
            plan,
            Some(QueryPlan {
                min_premiere_date: utc(2024, 6, 15, 0, 0, 0),
                max_premiere_date: None,
                is_complement: false,
            })
        );
    }

    #[test]
    fn before_maps_to_complement_lower_bound() {
        let plan = try_build_plan(Some("Before"), Some("2024-06-15"), None, fixed_utc_now());
        assert_eq!(
            plan,
            Some(QueryPlan {
                min_premiere_date: utc(2024, 6, 15, 0, 0, 0),
                max_premiere_date: None,
                is_complement: true,
            })
        );
    }

    #[test]
    fn equal_maps_to_day_window() {
        let plan = try_build_plan(Some("Equal"), Some("2024-06-15"), None, fixed_utc_now());
        assert_eq!(
            plan,
            Some(QueryPlan {
                min_premiere_date: utc(2024, 6, 15, 0, 0, 0),
                max_premiere_date: Some(utc(2024, 6, 16, 0, 0, 0)),
                is_complement: false,
            })
        );
    }

    #[test]
    fn newer_than_uses_cutoff_floored_to_whole_seconds() {
        let plan = try_build_plan(Some("NewerThan"), Some("3:days"), None, fixed_utc_now());
        assert_eq!(
            plan,
            Some(QueryPlan {
                min_premiere_date: utc(2026, 8, 13, 10, 30, 45),
                max_premiere_date: None,
                is_complement: false,
            })
        );
    }

    #[rstest]
    #[case("6:hours", utc(2026, 8, 16, 4, 30, 45))]
    #[case("2:weeks", utc(2026, 8, 2, 10, 30, 45))]
    #[case("1:months", utc(2026, 7, 16, 10, 30, 45))]
    #[case("1:years", utc(2025, 8, 16, 10, 30, 45))]
    #[case("3:DAYS", utc(2026, 8, 13, 10, 30, 45))] // the unit is lower-cased, as the engine does
    fn newer_than_unit_table_mirrors_engine(#[case] target: &str, #[case] expected: DateTime<Utc>) {
        let plan =
            try_build_plan(Some("NewerThan"), Some(target), None, fixed_utc_now()).expect("plan");
        assert_eq!(plan.min_premiere_date, expected);
    }

    #[test]
    fn newer_than_month_clamping_mirrors_engine() {
        let end_of_month = utc(2026, 3, 31, 12, 0, 0);
        let plan =
            try_build_plan(Some("NewerThan"), Some("1:months"), None, end_of_month).expect("plan");
        assert_eq!(plan.min_premiere_date, utc(2026, 2, 28, 12, 0, 0));
    }

    #[test]
    fn older_than_maps_to_complement_with_safety_margin() {
        let plan = try_build_plan(Some("OlderThan"), Some("2:years"), None, fixed_utc_now());
        assert_eq!(
            plan,
            Some(QueryPlan {
                min_premiere_date: utc(2024, 8, 16, 10, 30, 45) + OLDER_THAN_COMPLEMENT_MARGIN,
                max_premiere_date: None,
                is_complement: true,
            })
        );
    }

    #[rstest]
    #[case(Some("NotEqual"), "2024-06-15")]
    #[case(Some("Weekday"), "3")]
    #[case(Some("GreaterThan"), "2024-06-15")]
    #[case(Some("Contains"), "2024")]
    #[case(Some("after"), "2024-06-15")] // ordinal, as the engine's switch
    #[case(Some(""), "2024-06-15")]
    #[case(None, "2024-06-15")]
    fn non_riding_operators_stay_per_item(#[case] operator: Option<&str>, #[case] target: &str) {
        assert!(try_build_plan(operator, Some(target), None, fixed_utc_now()).is_none());
    }

    #[rstest]
    #[case("After", Some("junk"))]
    #[case("After", Some("2024-6-15"))]
    #[case("After", Some("15-06-2024"))]
    #[case("After", Some(""))]
    #[case("After", None)]
    #[case("Equal", Some("2024-06-15T00:00:00"))]
    #[case("NewerThan", Some("3days"))]
    #[case("NewerThan", Some("-1:days"))]
    #[case("NewerThan", Some("3:fortnights"))]
    #[case("NewerThan", Some(":days"))]
    #[case("NewerThan", Some("3:"))]
    #[case("NewerThan", Some("3:days:extra"))]
    #[case("NewerThan", None)]
    #[case("OlderThan", Some("2 years"))]
    fn unparsable_values_stay_per_item(#[case] operator: &str, #[case] target: Option<&str>) {
        assert!(try_build_plan(Some(operator), target, None, fixed_utc_now()).is_none());
    }

    #[rstest]
    #[case("2147483647:hours")]
    #[case("2147483647:days")]
    #[case("2147483647:weeks")]
    #[case("120001:months")]
    #[case("10001:years")]
    #[case("3000:years")]
    fn cutoffs_out_of_dotnets_range_stay_per_item(#[case] target: &str) {
        assert!(try_build_plan(Some("NewerThan"), Some(target), None, fixed_utc_now()).is_none());
    }

    #[tokio::test]
    async fn map_to_series_ids_collapses_to_distinct_series() {
        let a = series("A");
        let b = series("B");
        let episodes = [
            episode("a1", Some(&a)),
            episode("a2", Some(&a)),
            episode("b1", Some(&b)),
        ];
        let result = map_to_series_ids(&episodes, None).await.expect("map");
        assert_eq!(result, HashSet::from([id_of(&a), id_of(&b)]));
    }

    #[tokio::test]
    async fn map_to_series_ids_skips_unattributable_and_non_episodes() {
        let a = series("A");
        let episodes = [
            episode("a1", Some(&a)),
            episode("orphan", None),
            movie("Heat"),
        ];
        let result = map_to_series_ids(&episodes, None).await.expect("map");
        assert_eq!(result, HashSet::from([id_of(&a)]));
    }

    #[test]
    fn complement_is_pool_series_minus_excluded() {
        let recent = series("Recent");
        let old = series("Old");
        let dateless = series("Dateless");
        let pool = [recent.clone(), old.clone(), dateless.clone(), movie("Heat")];
        let result = complement_over_pool_series(&pool, &HashSet::from([id_of(&recent)]));
        assert_eq!(result, HashSet::from([id_of(&old), id_of(&dateless)]));
    }

    #[test]
    fn complement_all_pool_series_excluded_is_empty_hard_claim() {
        let only = series("Only");
        let pool = [only.clone(), movie("Heat")];
        let result = complement_over_pool_series(&pool, &HashSet::from([id_of(&only)]));
        assert!(result.is_empty());
    }
}
