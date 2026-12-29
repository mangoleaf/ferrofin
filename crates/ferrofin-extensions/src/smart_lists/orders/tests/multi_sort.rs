// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/MultiSortPipelineTests.cs`, transliterated: the single-order fast
//! path, multi-level layering, the non-final key simplification, random keys
//! in a multi-sort, child-aggregation wrapping and the direction of every
//! registered sort.
//!
//! `SmartList.ApplyMultipleOrders`, `ApplySortingCore` and
//! `WrapOrdersWithChildAggregation` are the free functions here, taking the
//! list's sort options and collection search depth. Upstream's `Assert.Same`
//! (the input list handed back) becomes equality of the result, and the
//! null-orders and empty-orders tests are one: a slice is never null. The
//! five `WrapOrdersWithChildAggregation_…ReturnsTheSameOrdersListUnchanged`
//! tests are the cases of one.
//!
//! Left out, with the round-robin orders (an open work item):
//! `PrepareRoundRobinPositions_*` (all seven) and
//! `RoundRobinDescending_WithALaterSort_PlaysTheSameOrderAsOnItsOwn`. In
//! `IsDescendingOrder_MatchesTheDescendingSuffix_ForEveryRegisteredSortName`
//! the sorts not yet ported are checked to report so instead.

use rstest::rstest;

use super::*;
use crate::smart_lists::model::SortOrder;

/// `TestItems.Mov(name, sortName: …)`.
fn movie_sorted_as(name: &str, sort_name: &str) -> BaseItemEntity {
    BaseItemEntity {
        sort_name: Some(sort_name.to_owned()),
        ..movie(name)
    }
}

/// `TestItems.Ep(series, season, episode)`: named "Show S01E01".
fn ep(series: &str, season: i64, number: i64) -> BaseItemEntity {
    BaseItemEntity {
        series_name: Some(series.to_owned()),
        ..episode(
            &format!("{series} S{season:02}E{number:02}"),
            Some(season),
            Some(number),
        )
    }
}

/// `TestItems.Track(album, disc, track, name)`.
fn track(album: &str, disc: i64, number: i64, name: &str) -> BaseItemEntity {
    BaseItemEntity {
        album: Some(album.to_owned()),
        parent_index_number: Some(disc),
        index_number: Some(number),
        sort_name: Some(name.to_owned()),
        ..audio(name)
    }
}

fn sort_option(sort_by: &str, sort_order: SortOrder) -> SortOption {
    SortOption {
        sort_by: sort_by.to_owned(),
        sort_order,
        group_by_field: None,
        within_group_order: None,
        air_block_window_days: None,
    }
}

fn multi(items: &[&BaseItemEntity], orders: &[Order]) -> Vec<String> {
    names(&apply_multiple_orders(
        items,
        orders,
        None,
        0,
        &no_context(),
    ))
}

fn core(items: &[&BaseItemEntity], orders: &[Order]) -> Vec<String> {
    names(&apply_sorting_core(items, orders, &no_context()))
}

fn sorted_ids(rows: &[&BaseItemEntity]) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = rows.iter().map(|r| id_of(r)).collect();
    ids.sort_unstable();
    ids
}

// ---- Empty orders ----

#[test]
fn apply_multiple_orders_without_orders_returns_the_items_untouched() {
    let rows = [movie("Zebra"), movie("Alpha"), movie("Middle")];
    let items = refs(&rows);
    assert_eq!(multi(&items, &[]), ["Zebra", "Alpha", "Middle"]);
}

// ---- Single-sort fast path vs. the multi-sort core ----

#[rstest]
#[case(false)]
#[case(true)]
fn single_order_fast_path_agrees_with_apply_sorting_core(#[case] descending: bool) {
    let s2e1 = ep("Show", 2, 1);
    let s1e2 = ep("Show", 1, 2);
    let s1e1 = ep("Show", 1, 1);
    let s2e2 = ep("Show", 2, 2);
    let items = [&s2e1, &s1e2, &s1e1, &s2e2];
    let expected: &[&str] = if descending {
        &["Show S02E02", "Show S02E01", "Show S01E02", "Show S01E01"]
    } else {
        &["Show S01E01", "Show S01E02", "Show S02E01", "Show S02E02"]
    };
    let name = if descending {
        "SeasonNumber Descending"
    } else {
        "SeasonNumber Ascending"
    };
    assert_eq!(multi(&items, &[order(name)]), expected);
    assert_eq!(core(&items, &[order(name)]), expected);
}

// ---- Multi-level layering ----

#[test]
fn three_level_sort_each_level_only_breaks_the_ties_above_it() {
    let item1 = BaseItemEntity {
        production_year: Some(2000),
        community_rating: Some(5.0),
        ..movie_sorted_as("Item1", "A")
    };
    let item2 = BaseItemEntity {
        production_year: Some(2000),
        community_rating: Some(3.0),
        ..movie_sorted_as("Item2", "A")
    };
    let item3 = BaseItemEntity {
        production_year: Some(2000),
        community_rating: Some(1.0),
        ..movie_sorted_as("Item3", "B")
    };
    let item4 = BaseItemEntity {
        production_year: Some(1990),
        community_rating: Some(9.0),
        ..movie_sorted_as("Item4", "Z")
    };
    let items = [&item1, &item3, &item4, &item2];
    let orders = [
        order("ProductionYear Ascending"),
        order("Name Ascending"),
        order("CommunityRating Ascending"),
    ];
    assert_eq!(multi(&items, &orders), ["Item4", "Item2", "Item1", "Item3"]);
}

#[test]
fn ascending_primary_and_descending_secondary_apply_independently() {
    let beta = BaseItemEntity {
        production_year: Some(2000),
        ..movie("Beta")
    };
    let alpha = BaseItemEntity {
        production_year: Some(2000),
        ..movie("Alpha")
    };
    let zulu = BaseItemEntity {
        production_year: Some(1990),
        ..movie("Zulu")
    };
    let orders = [order("ProductionYear Ascending"), order("Name Descending")];
    assert_eq!(
        multi(&[&beta, &zulu, &alpha], &orders),
        ["Zulu", "Beta", "Alpha"]
    );
}

// ---- Non-final key simplification: dates ----

#[test]
fn a_non_final_date_key_is_truncated_to_the_day() {
    let morning = BaseItemEntity {
        date_created: Some(utc_hms(2024, 3, 1, 8, 0, 0)),
        ..movie("Alpha")
    };
    let evening = BaseItemEntity {
        date_created: Some(utc_hms(2024, 3, 1, 20, 0, 0)),
        ..movie("Beta")
    };
    assert!(matches!(
        order("DateCreated Ascending").sort_key(&morning, &no_context(), None),
        SortKey::Date(_)
    ));
    let orders = [order("DateCreated Ascending"), order("Name Descending")];
    assert_eq!(core(&[&morning, &evening], &orders), ["Beta", "Alpha"]);
}

#[test]
fn a_final_date_key_keeps_its_time() {
    let dawn = BaseItemEntity {
        production_year: Some(2000),
        date_created: Some(utc_hms(2024, 3, 1, 8, 0, 0)),
        ..movie("Dawn")
    };
    let dusk = BaseItemEntity {
        production_year: Some(2000),
        date_created: Some(utc_hms(2024, 3, 1, 20, 0, 0)),
        ..movie("Dusk")
    };
    let orders = [
        order("ProductionYear Ascending"),
        order("DateCreated Ascending"),
    ];
    assert_eq!(core(&[&dusk, &dawn], &orders), ["Dawn", "Dusk"]);
}

// ---- Non-final key simplification: composite keys ----

#[test]
fn a_non_final_composite_key_drops_its_tie_breakers() {
    let track_low = track("X", 1, 1, "Alpha");
    let track_high = track("X", 1, 2, "Bravo");
    assert!(matches!(
        order("TrackNumber Ascending").sort_key(&track_low, &no_context(), None),
        SortKey::Tuple(_)
    ));
    let orders = [order("TrackNumber Ascending"), order("Name Descending")];
    assert_eq!(
        core(&[&track_low, &track_high], &orders),
        ["Bravo", "Alpha"]
    );
}

#[test]
fn a_final_composite_key_keeps_its_tie_breakers() {
    let track_low = BaseItemEntity {
        production_year: Some(2000),
        ..track("X", 1, 1, "Alpha")
    };
    let track_high = BaseItemEntity {
        production_year: Some(2000),
        ..track("X", 1, 2, "Bravo")
    };
    let orders = [
        order("ProductionYear Ascending"),
        order("TrackNumber Ascending"),
    ];
    assert_eq!(
        core(&[&track_high, &track_low], &orders),
        ["Alpha", "Bravo"]
    );
}

// ---- Random keys in a multi-sort ----

#[test]
fn a_non_final_random_order_still_lets_the_secondary_break_a_tie() {
    // The random keys are drawn per id, so two rows sharing an id tie.
    let favoured = movie("Zeta");
    let other = BaseItemEntity {
        id: favoured.id.clone(),
        ..movie("Alpha")
    };
    let orders = [order("Random"), order("Name Descending")];
    assert_eq!(core(&[&favoured, &other], &orders), ["Zeta", "Alpha"]);
}

#[test]
fn a_single_random_order_returns_a_permutation_of_the_input() {
    let rows: Vec<BaseItemEntity> = (0..10).map(|i| movie(&format!("Item{i:02}"))).collect();
    let items = refs(&rows);
    let result = apply_multiple_orders(&items, &[order("Random")], None, 0, &no_context());
    assert_eq!(sorted_ids(&result), sorted_ids(&items));
}

#[test]
fn a_random_order_with_a_secondary_returns_a_permutation_of_the_input() {
    let rows: Vec<BaseItemEntity> = (0..10).map(|i| movie(&format!("Item{i:02}"))).collect();
    let items = refs(&rows);
    let orders = [order("Random"), order("Name Ascending")];
    let result = apply_sorting_core(&items, &orders, &no_context());
    assert_eq!(sorted_ids(&result), sorted_ids(&items));
}

// ---- WrapOrdersWithChildAggregation ----

#[rstest]
#[case(None, 3, "DateCreated Ascending")]
#[case(Some(Vec::new()), 3, "DateCreated Ascending")]
#[case(Some(vec![sort_option("DateCreated", SortOrder::Ascending)]), 0, "DateCreated Ascending")]
#[case(Some(vec![sort_option("DateCreated", SortOrder::Ascending)]), -1, "DateCreated Ascending")]
#[case(Some(vec![sort_option("Name", SortOrder::Ascending)]), 3, "Name Ascending")]
fn wrapping_leaves_the_orders_unchanged(
    #[case] sort_options: Option<Vec<SortOption>>,
    #[case] depth: i32,
    #[case] sort: &str,
) {
    let orders = [order(sort)];
    let result = wrap_orders_with_child_aggregation(&orders, sort_options.as_deref(), depth);
    assert_eq!(result, orders);
}

#[test]
fn wrapping_mixed_fields_wraps_only_the_supported_one_at_its_index() {
    let date_order = order("DateCreated Descending");
    let name_order = order("Name Ascending");
    let orders = [date_order.clone(), name_order.clone()];
    let options = [
        sort_option("DateCreated", SortOrder::Descending),
        sort_option("Name", SortOrder::Ascending),
    ];
    let result = wrap_orders_with_child_aggregation(&orders, Some(options.as_slice()), 2);
    assert_eq!(result.len(), 2);
    assert!(matches!(result[0].kind, OrderKind::ChildAggregating(_)));
    assert_eq!(
        result[0].name(),
        format!("{} (Child Aggregate)", date_order.name())
    );
    assert!(result[0].is_descending());
    assert_eq!(result[1], name_order);
}

#[test]
fn wrapping_leaves_orders_past_the_sort_options_unwrapped() {
    // Orders pair with sort options by index; one past the end stays as it
    // is, even on a field that qualifies.
    let second_date = order("DateCreated Descending");
    let orders = [order("DateCreated Ascending"), second_date.clone()];
    let options = [sort_option("DateCreated", SortOrder::Ascending)];
    let result = wrap_orders_with_child_aggregation(&orders, Some(options.as_slice()), 2);
    assert_eq!(result.len(), 2);
    assert!(matches!(result[0].kind, OrderKind::ChildAggregating(_)));
    assert_eq!(result[1], second_date);
}

// ---- IsDescendingOrder ----

#[rstest]
#[case(true, false)] // the wrapper descending, the inner order ascending
#[case(false, true)] // the wrapper ascending, the inner order descending
fn a_child_aggregating_orders_direction_is_the_wrappers(
    #[case] wrapper_descending: bool,
    #[case] inner_descending: bool,
) {
    let inner = order(if inner_descending {
        "Name Descending"
    } else {
        "Name Ascending"
    });
    let wrapped = Order::child_aggregating(inner, wrapper_descending, "DateCreated", 0);
    assert_eq!(wrapped.is_descending(), wrapper_descending);
}

const REGISTERED_SORT_NAMES: &[&str] = &[
    "Name Ascending",
    "Name Descending",
    "Name (Ignore Articles) Ascending",
    "Name (Ignore Articles) Descending",
    "ProductionYear Ascending",
    "ProductionYear Descending",
    "DateCreated Ascending",
    "DateCreated Descending",
    "Similarity Ascending",
    "Similarity Descending",
    "ReleaseDate Ascending",
    "ReleaseDate Descending",
    "CommunityRating Ascending",
    "CommunityRating Descending",
    "PlayCount (owner) Ascending",
    "PlayCount (owner) Descending",
    "PlayCount (all users) Ascending",
    "PlayCount (all users) Descending",
    "LastPlayed (owner) Ascending",
    "LastPlayed (owner) Descending",
    "LastPlayed (all users) Ascending",
    "LastPlayed (all users) Descending",
    "Runtime Ascending",
    "Runtime Descending",
    "Resolution Ascending",
    "Resolution Descending",
    "SeriesName Ascending",
    "SeriesName Descending",
    "SeriesName (Ignore Articles) Ascending",
    "SeriesName (Ignore Articles) Descending",
    "AlbumName Ascending",
    "AlbumName Descending",
    "Artist Ascending",
    "Artist Descending",
    "TrackNumber Ascending",
    "TrackNumber Descending",
    "SeasonNumber Ascending",
    "SeasonNumber Descending",
    "EpisodeNumber Ascending",
    "EpisodeNumber Descending",
    "Random",
    "Rule Block Order Ascending",
    "Rule Block Order Descending",
    "External List Order Ascending",
    "External List Order Descending",
    "LastEpisodeAirDate Ascending",
    "LastEpisodeAirDate Descending",
    "Round Robin Ascending",
    "Round Robin Descending",
    "Random Round Robin",
    "Shuffled Round Robin",
    "Least Recently Watched Round Robin",
    "NoOrder",
];

#[test]
fn every_registered_sort_is_descending_exactly_when_its_name_says_so() {
    for name in REGISTERED_SORT_NAMES {
        match create_order(Some(name)) {
            Ok(built) => {
                let expected = name.ends_with(" Descending") && *name != "Round Robin Descending";
                assert_eq!(built.is_descending(), expected, "{name}");
            }
            Err(OrderError::NotYetPorted(reported)) => assert_eq!(reported, *name),
        }
    }
}
