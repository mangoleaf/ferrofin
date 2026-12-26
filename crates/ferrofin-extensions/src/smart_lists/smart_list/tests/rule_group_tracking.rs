// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/RuleGroupTrackingTests.cs`: `track_rule_groups` lets a caller run
//! one merged pass and still learn which rule groups each match came from.
//! Episodes expanded from a series that matched a `Collections` rule skip
//! that rule in every group, so their mapping checks each group's
//! `Collections` rule against the series. Every case is transliterated.

use uuid::Uuid;

use super::{Fixture, block, genre_block, playlist_dto, sorted};
use crate::smart_lists::model::{Expression, ExpressionSet};
use crate::smart_lists::smart_list::SmartList;

fn make_list(media_type: &str, track: bool, sets: Vec<ExpressionSet>) -> SmartList {
    let mut list = SmartList::from_playlist(&playlist_dto(&[media_type], sets)).expect("list");
    list.track_rule_groups = track;
    list
}

fn movie_list(track: bool, sets: Vec<ExpressionSet>) -> SmartList {
    make_list("Movie", track, sets)
}

/// A "Collections Equal X" group with "include episodes within series" on.
fn series_collection_block(collection: &str, max_items: Option<i32>) -> ExpressionSet {
    ExpressionSet {
        max_items,
        ..block(vec![Expression {
            include_episodes_within_series: Some(true),
            ..Expression::new("Collections", "Equal", collection)
        }])
    }
}

/// A series in the named collection, with its episodes.
async fn series_in_collection(fx: &Fixture, collection: &str, count: i64) -> (Uuid, Vec<Uuid>) {
    let (show, episodes) = fx.series(&format!("{collection} Show"), count).await;
    fx.collection(collection, &[], &[show]).await;
    (show, episodes)
}

#[tokio::test]
async fn tracking_maps_each_returned_item_to_every_group_it_matched() {
    let fx = Fixture::new().await;
    let drama = fx.movie("Drama Only", &["Drama"]).await;
    let comedy = fx.movie("Comedy Only", &["Comedy"]).await;
    let dramedy = fx.movie("Dramedy", &["Drama", "Comedy"]).await;
    let action = fx.movie("Action Only", &["Action"]).await;
    let mut list = movie_list(
        true,
        vec![genre_block("Drama", None), genre_block("Comedy", None)],
    );
    let result = fx
        .filter(&mut list, &[drama, comedy, dramedy, action])
        .await;
    assert_eq!(result.len(), 3);
    assert!(!result.contains(&action));
    let mappings = list.item_group_mappings();
    assert_eq!(mappings[&drama], [0]);
    assert_eq!(mappings[&comedy], [1]);
    assert_eq!(mappings[&dramedy], [0, 1]);
    assert!(!mappings.contains_key(&action));
}

/// The broken group comes first, so dropping it from the compiled rules
/// and shifting the later groups down would map the drama to group 0.
#[tokio::test]
async fn tracking_group_whose_only_rule_fails_to_compile_matches_nothing_and_keeps_later_indices() {
    let fx = Fixture::new().await;
    let drama = fx.movie("Drama Only", &["Drama"]).await;
    let action = fx.movie("Action Only", &["Action"]).await;
    let broken = || block(vec![Expression::new("NoSuchField", "Contains", "anything")]);
    // Alone, the broken group has no rules and matches the whole pool.
    assert_eq!(
        fx.filter(&mut movie_list(true, vec![broken()]), &[drama, action])
            .await
            .len(),
        2
    );
    let mut list = movie_list(true, vec![broken(), genre_block("Drama", None)]);
    let result = fx.filter(&mut list, &[drama, action]).await;
    assert_eq!(result, [drama]);
    assert_eq!(list.item_group_mappings()[&drama], [1]);
    assert!(
        list.item_group_mappings()
            .values()
            .all(|groups| !groups.contains(&0))
    );
}

#[tokio::test]
async fn no_tracking_without_per_group_limits_or_rule_block_order_records_no_mappings() {
    let fx = Fixture::new().await;
    let drama = fx.movie("Drama Only", &["Drama"]).await;
    let comedy = fx.movie("Comedy Only", &["Comedy"]).await;
    let mut list = movie_list(
        false,
        vec![genre_block("Drama", None), genre_block("Comedy", None)],
    );
    assert_eq!(fx.filter(&mut list, &[drama, comedy]).await.len(), 2);
    assert!(list.item_group_mappings().is_empty());
}

/// Each expanded episode maps only to the group whose collection holds its
/// series; mapped to both, two bumper pools would hold the same set.
#[tokio::test]
async fn tracking_expanded_episodes_map_only_to_the_group_that_expanded_their_series() {
    let fx = Fixture::new().await;
    let (idents_show, idents) = series_in_collection(&fx, "Idents", 2).await;
    let (promos_show, promos) = series_in_collection(&fx, "Promos", 1).await;
    let mut list = make_list(
        "Episode",
        true,
        vec![
            series_collection_block("Idents", None),
            series_collection_block("Promos", None),
        ],
    );
    let result = fx.filter(&mut list, &[idents_show, promos_show]).await;
    assert_eq!(
        sorted(result),
        sorted([idents.clone(), promos.clone()].concat())
    );
    for episode in &idents {
        assert_eq!(list.item_group_mappings()[episode], [0]);
    }
    for episode in &promos {
        assert_eq!(list.item_group_mappings()[episode], [1]);
    }
}

/// E02 of the Idents series passes only the Promos group's name rule, and
/// only because the `Collections` rule is skipped; its series is not in
/// Promos, so it must not map to that group.
#[tokio::test]
async fn tracking_expanded_episode_not_mapped_to_group_whose_collections_rule_its_series_fails() {
    let fx = Fixture::new().await;
    let (idents_show, idents) = series_in_collection(&fx, "Idents", 2).await;
    let collection_and_name = |collection: &str, name: &str| {
        block(vec![
            Expression {
                include_episodes_within_series: Some(true),
                ..Expression::new("Collections", "Equal", collection)
            },
            Expression::new("Name", "Contains", name),
        ])
    };
    let mut list = make_list(
        "Episode",
        true,
        vec![
            collection_and_name("Idents", "E01"),
            collection_and_name("Promos", "E02"),
        ],
    );
    fx.filter(&mut list, &[idents_show]).await;
    assert_eq!(list.item_group_mappings()[&idents[0]], [0]);
    assert!(!list.item_group_mappings().contains_key(&idents[1]));
}

/// Tracking does not change which episodes match.
#[tokio::test]
async fn no_tracking_expanded_episodes_same_result_as_tracked() {
    let fx = Fixture::new().await;
    let (idents_show, idents) = series_in_collection(&fx, "Idents", 2).await;
    let (promos_show, promos) = series_in_collection(&fx, "Promos", 1).await;
    let mut list = make_list(
        "Episode",
        false,
        vec![
            series_collection_block("Idents", None),
            series_collection_block("Promos", None),
        ],
    );
    let result = fx.filter(&mut list, &[idents_show, promos_show]).await;
    assert_eq!(sorted(result), sorted([idents, promos].concat()));
    assert!(list.item_group_mappings().is_empty());
}

/// Per-group `MaxItems` turns tracking on by itself; expanded episodes
/// without a mapping would all be dropped by the per-group limits.
#[tokio::test]
async fn per_group_max_items_keeps_expanded_episodes_within_each_groups_limit() {
    let fx = Fixture::new().await;
    let (idents_show, idents) = series_in_collection(&fx, "Idents", 3).await;
    let (promos_show, promos) = series_in_collection(&fx, "Promos", 3).await;
    let mut list = make_list(
        "Episode",
        false,
        vec![
            series_collection_block("Idents", Some(1)),
            series_collection_block("Promos", Some(2)),
        ],
    );
    let result = fx.filter(&mut list, &[idents_show, promos_show]).await;
    assert_eq!(result.iter().filter(|id| idents.contains(id)).count(), 1);
    assert_eq!(result.iter().filter(|id| promos.contains(id)).count(), 2);
}
