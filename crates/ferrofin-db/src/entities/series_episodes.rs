//! `Series.GetEpisodes` and `Season.GetEpisodes` (v12.4
//! `MediaBrowser.Controller/Entities/TV/Series.cs` `GetEpisodes`,
//! `GetSeasonEpisodes`, `FilterEpisodesBySeason`) over the rows of one series:
//! which episodes a season lists, in aired order, and the whole series walked
//! season by season.
//!
//! Here, beside the entity, because `GET /Shows/{seriesId}/Episodes` and a cast
//! that continues into the series (`SessionManager.SendPlayCommand`) both list
//! a series this way, and the API handlers may not depend on `ferrofin-core`.

use std::collections::{HashMap, HashSet};

use ferrofin_model::entities_media::AiredEpisodeOrder;
use ferrofin_util::stable_sort::stable_sort_by;
use ferrofin_util::string_extensions::compare_ordinal_ignore_case;
use uuid::Uuid;

use super::base_items::{
    BaseItemEntity, aired_episode_order, is_virtual_location, presentation_key, relation_id,
};

/// One episode of the series: its aired position, its row, and the season it
/// resolves to, as an index into the series' seasons.
type SeasonEpisodeRow = (AiredEpisodeOrder, BaseItemEntity, Option<usize>);

/// The episodes of one series in the order upstream lists them.
///
/// `rows` are the series' `Season` and `Episode` rows in `SortName` order, as
/// `Series.GetEpisodes` reads them: under the series' presentation key, with
/// the request's user and missing rule. With `selected`, only that season's
/// episodes are listed (`Season.GetEpisodes`); without, every season of
/// `rows` in turn (`Series.GetEpisodes`), a special listed in each season it
/// belongs to keeping only its last appearance, so a positioned special stays
/// in its aired season, not in season 0. An episode no listed season takes is
/// left out.
///
/// An episode's season is the one its `SeasonId`, else its `ParentId`, names
/// (`season_by_id` reads one `rows` lacks; a row that is not a season counts as
/// none), else for an episode stored directly under `series_id` the listed
/// season with its season number (`Episode.FindSeasonId`). `include_specials`
/// is `DisplaySpecialsWithinSeasons`.
///
/// # Errors
///
/// `season_by_id`'s.
pub async fn series_episode_rows<E, F, Fut>(
    rows: Vec<BaseItemEntity>,
    selected: Option<BaseItemEntity>,
    series_id: Uuid,
    include_specials: bool,
    mut season_by_id: F,
) -> Result<Vec<BaseItemEntity>, E>
where
    F: FnMut(Uuid) -> Fut,
    Fut: Future<Output = Result<Option<BaseItemEntity>, E>>,
{
    // The series' seasons, then any season an episode names that the query
    // did not return. Episodes refer to them by index, so no row is copied
    // per episode (gl-1003).
    let mut seasons = Vec::new();
    let mut episode_items = Vec::new();
    for row in rows {
        if row.type_.ends_with("Season") {
            seasons.push(row);
        } else if row.type_.ends_with("Episode") {
            episode_items.push(row);
        }
    }
    if let Some(season) = &selected
        && !seasons
            .iter()
            .any(|known| known.id.eq_ignore_ascii_case(&season.id))
    {
        seasons.push(season.clone());
    }
    // The seasons listed when none is selected: those read for an episode
    // alone follow them.
    let listed = seasons.len();
    let mut known_seasons: HashMap<Uuid, Option<usize>> = seasons
        .iter()
        .enumerate()
        .filter_map(|(index, season)| Uuid::parse_str(&season.id).ok().map(|id| (id, Some(index))))
        .collect();
    let mut episode_rows = Vec::with_capacity(episode_items.len());
    for row in episode_items {
        let season_id =
            relation_id(row.season_id.as_deref()).or_else(|| relation_id(row.parent_id.as_deref()));
        let episode_season = if let Some(id) = season_id {
            if let Some(season) = known_seasons.get(&id) {
                *season
            } else {
                let season = season_by_id(id)
                    .await?
                    .filter(|item| item.type_.ends_with("Season"))
                    .map(|season| {
                        seasons.push(season);
                        seasons.len() - 1
                    });
                known_seasons.insert(id, season);
                season
            }
        } else {
            None
        };
        // Episode.FindSeasonId also resolves episodes stored directly under
        // the series by their physical season number when SeasonId is empty.
        let episode_season = episode_season.or_else(|| {
            (relation_id(row.parent_id.as_deref()) == Some(series_id))
                .then(|| {
                    seasons[..listed]
                        .iter()
                        .position(|season| season.index_number == row.parent_index_number)
                })
                .flatten()
        });
        episode_rows.push((aired_episode_order(&row), row, episode_season));
    }
    let listed_rows = if let Some(season) = selected {
        season_episode_rows(
            &episode_rows,
            &seasons,
            &season,
            include_specials,
            !include_specials,
        )
    } else {
        // Series.GetEpisodes keeps the last appearance of a positioned special,
        // placing it in its aired season rather than duplicating season zero.
        let mut flattened = Vec::new();
        for season in &seasons[..listed] {
            flattened.extend(season_episode_rows(
                &episode_rows,
                &seasons,
                season,
                include_specials,
                false,
            ));
        }
        let mut seen = HashSet::new();
        flattened.reverse();
        flattened.retain(|&index| seen.insert(episode_rows[index].1.id.as_str()));
        flattened.reverse();
        flattened
    };
    Ok(take_episode_rows(episode_rows, listed_rows))
}

/// `FilterEpisodesBySeason` for `season`, in aired order: the indexes into
/// `episodes` of the ones it lists. An episode's season is its index into
/// `seasons`.
fn season_episode_rows(
    episodes: &[SeasonEpisodeRow],
    seasons: &[BaseItemEntity],
    season: &BaseItemEntity,
    include_specials: bool,
    require_ancestry: bool,
) -> Vec<usize> {
    let number = season.index_number;
    let season_key = presentation_key(season);
    let support_specials = include_specials && number.is_some_and(|number| number != 0);
    let mut matches: Vec<_> = episodes
        .iter()
        .enumerate()
        .filter(|(_, (order, item, item_season))| {
            let item_season = item_season.and_then(|index| seasons.get(index));
            let same_season = item_season
                .is_some_and(|known| presentation_key(known).eq_ignore_ascii_case(season_key));
            if require_ancestry && !same_season {
                return false;
            }
            let current = if support_specials {
                order
                    .airs_after_season
                    .or(order.airs_before_season)
                    .or(item.parent_index_number)
            } else {
                item.parent_index_number
            };
            if current.is_some() && number.is_some() && current == number {
                return true;
            }
            if current.is_none() && number.is_none() && is_virtual_location(season) {
                return item_season.is_none_or(is_virtual_location);
            }
            same_season
        })
        .collect();
    // `LibraryManager.Sort`'s LINQ `OrderBy`, stable: ties keep the query's order.
    if number == Some(0) {
        // `SortNameComparer`: `OrdinalIgnoreCase`, a null `SortName` first.
        matches.sort_by(|(_, (_, left, _)), (_, (_, right, _))| {
            match (left.sort_name.as_deref(), right.sort_name.as_deref()) {
                (Some(left), Some(right)) => compare_ordinal_ignore_case(left, right),
                (left, right) => left.is_some().cmp(&right.is_some()),
            }
        });
    } else {
        // The aired-order comparer is not a total order, on which `sort_by` may panic.
        stable_sort_by(&mut matches, |(_, (left, _, _)), (_, (right, _, _))| {
            left.compare(right)
        });
    }
    matches.into_iter().map(|(index, _)| index).collect()
}

/// Moves the rows at `indexes` out of `episodes`, in that order. An index
/// is taken once; [`season_episode_rows`] and the all-seasons dedup never
/// repeat one.
fn take_episode_rows(episodes: Vec<SeasonEpisodeRow>, indexes: Vec<usize>) -> Vec<BaseItemEntity> {
    let mut rows: Vec<_> = episodes.into_iter().map(|(_, row, _)| Some(row)).collect();
    indexes
        .into_iter()
        .filter_map(|index| {
            let row = rows.get_mut(index).and_then(Option::take);
            debug_assert!(row.is_some(), "episode row {index} missing or listed twice");
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{SeasonEpisodeRow, season_episode_rows};
    use crate::entities::base_items::{BaseItemEntity, aired_episode_order};

    fn season(number: Option<i64>, key: &str, physical: bool) -> BaseItemEntity {
        BaseItemEntity {
            type_: "Season".to_owned(),
            index_number: number,
            presentation_unique_key: Some(key.to_owned()),
            path: physical.then(|| "/media/season".to_owned()),
            ..Default::default()
        }
    }
    /// An episode whose season is `parent`, an index into the test's seasons.
    fn row(
        name: &str,
        number: Option<i64>,
        index: i64,
        air: &serde_json::Value,
        parent: Option<usize>,
    ) -> SeasonEpisodeRow {
        let item = BaseItemEntity {
            name: Some(name.to_owned()),
            type_: "Episode".to_owned(),
            parent_index_number: number,
            index_number: Some(index),
            data: Some(air.to_string()),
            path: Some("/media/episode.mkv".to_owned()),
            ..Default::default()
        };
        (aired_episode_order(&item), item, parent)
    }
    /// The names of the episodes [`season_episode_rows`] lists for `season`.
    fn listed(
        rows: &[SeasonEpisodeRow],
        seasons: &[BaseItemEntity],
        season: &BaseItemEntity,
        include_specials: bool,
        require_ancestry: bool,
    ) -> Vec<String> {
        season_episode_rows(rows, seasons, season, include_specials, require_ancestry)
            .into_iter()
            .map(|index| rows[index].1.name.clone().unwrap())
            .collect()
    }
    #[test]
    fn season_special_policy_and_aired_order_preserve_the_physical_specials_season() {
        let seasons = [season(Some(0), "zero", true), season(Some(1), "one", true)];
        let [zero, one] = [&seasons[0], &seasons[1]];
        // Input is SortName order; special's title deliberately sorts last.
        let rows = vec![
            row("One", Some(1), 1, &serde_json::json!({}), Some(1)),
            row("Two", Some(1), 2, &serde_json::json!({}), Some(1)),
            row(
                "Z Special",
                Some(0),
                4,
                &serde_json::json!({"AirsBeforeSeasonNumber":1,"AirsBeforeEpisodeNumber":2}),
                Some(0),
            ),
        ];
        assert_eq!(listed(&rows, &seasons, one, false, true), ["One", "Two"]);
        assert_eq!(
            listed(&rows, &seasons, one, true, false),
            ["One", "Z Special", "Two"]
        );
        assert_eq!(listed(&rows, &seasons, zero, true, false), ["Z Special"]);
        assert_eq!(listed(&rows, &seasons, one, false, false), ["One", "Two"]);
    }
    #[test]
    fn unknown_virtual_season_and_presentation_fallback_follow_source_rules() {
        let unknown = season(None, "unknown", false);
        let seasons = [
            season(Some(8), "elsewhere", false),
            season(Some(8), "physical", true),
            season(Some(99), "UNKNOWN", true),
        ];
        let rows = vec![
            row("No parent", None, 1, &serde_json::json!({}), None),
            row("Virtual parent", None, 2, &serde_json::json!({}), Some(0)),
            row("Physical parent", None, 3, &serde_json::json!({}), Some(1)),
            row("Key fallback", Some(8), 4, &serde_json::json!({}), Some(2)),
        ];
        assert_eq!(
            listed(&rows, &seasons, &unknown, true, false),
            ["No parent", "Virtual parent", "Key fallback"]
        );
        assert_eq!(
            listed(&rows, &seasons, &unknown, false, true),
            ["Key fallback"]
        );
        let physical_unknown = season(None, "unknown", true);
        assert_eq!(
            listed(&rows, &seasons, &physical_unknown, true, false),
            ["Key fallback"]
        );
    }
    #[test]
    fn specials_zero_keeps_sort_name_and_negative_seasons_use_airs_after_precedence() {
        let seasons = [season(Some(0), "zero", true)];
        let zero = &seasons[0];
        let negative = season(Some(-1), "negative", true);
        let rows = vec![
            row(
                "Alpha",
                Some(0),
                7,
                &serde_json::json!({"AirsAfterSeasonNumber":-1,"AirsBeforeSeasonNumber":2}),
                Some(0),
            ),
            row(
                "Beta",
                Some(0),
                1,
                &serde_json::json!({"AirsBeforeSeasonNumber":-1}),
                Some(0),
            ),
        ];
        assert_eq!(
            listed(&rows, &seasons, zero, true, false),
            ["Alpha", "Beta"]
        );
        assert_eq!(
            listed(&rows, &seasons, &negative, true, false),
            ["Beta", "Alpha"]
        );
        let found = listed(&rows, &seasons, &negative, false, true);
        assert!(found.is_empty(), "{found:?}");
    }
    #[test]
    fn regular_episode_aired_season_numbers_are_used_and_bad_data_is_neutral() {
        let one = season(Some(1), "one", true);
        let seasons = [season(Some(2), "two", true)];
        let rows = vec![row(
            "Moved",
            Some(2),
            1,
            &serde_json::json!({"AirsAfterSeasonNumber":1,"AirsBeforeSeasonNumber":3}),
            Some(0),
        )];
        assert_eq!(listed(&rows, &seasons, &one, true, false), ["Moved"]);
        let found = listed(&rows, &seasons, &one, false, true);
        assert!(found.is_empty(), "{found:?}");
        let item = BaseItemEntity {
            parent_index_number: Some(3),
            data: Some("broken".to_owned()),
            ..Default::default()
        };
        assert_eq!(aired_episode_order(&item).airs_before_season, None);
        assert_eq!(aired_episode_order(&item).season, Some(3));
    }
}
