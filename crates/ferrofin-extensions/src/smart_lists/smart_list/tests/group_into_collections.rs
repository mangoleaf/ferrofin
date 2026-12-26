// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/GroupIntoCollectionsTests.cs`: *group into collections* replaces
//! every matched item with the collections that directly hold it, after
//! the container matching and the expansion and before the sort and both
//! limits. Items in no collection and containers stay; an episode or a
//! season groups through its series; the list's own collection and every
//! other smart collection are never emitted; an emitted collection takes
//! its members' rule groups.
//!
//! Left out: `RuleBlockOrder_CollectionInheritsMemberGroups`, because the
//! rule-block order is not ported yet (the per-group-limit case checks the
//! same inherited mapping), and `SimilarTo_CollectionInheritsBestMemberScore`,
//! because `SimilarTo` scoring is not ported yet.

use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use uuid::Uuid;

use super::{Fixture, block, collection_dto, genre_block, genres_of};
use crate::smart_lists::model::{Expression, ExpressionSet};
use crate::smart_lists::smart_list::SmartList;

#[derive(Default, Clone, Copy)]
struct Options {
    match_by_members: bool,
    max_items: Option<i32>,
    jellyfin_collection_id: Option<Uuid>,
    off: bool,
}

/// A smart collection with the grouping on.
fn make_list(media_types: &[&str], sets: Vec<ExpressionSet>, options: Options) -> SmartList {
    let mut dto = collection_dto(media_types, sets);
    dto.common.group_into_collections = !options.off;
    dto.common.match_by_members = options.match_by_members;
    dto.common.max_items = options.max_items;
    dto.jellyfin_collection_id = options.jellyfin_collection_id.map(|id| id.to_string());
    SmartList::from_collection(&dto).expect("list")
}

fn action_list(media_types: &[&str]) -> SmartList {
    make_list(
        media_types,
        vec![genre_block("Action", None)],
        Options::default(),
    )
}

/// A season of `series` with `genres`.
async fn season_of(fx: &Fixture, series: Uuid, name: &str, genres: &[&str]) -> Uuid {
    fx.item(BaseItemKind::Season, name, |r| {
        r.series_id = Some(guid_to_db(series));
        r.parent_id = Some(guid_to_db(series));
        r.genres = genres_of(genres);
    })
    .await
}

#[tokio::test]
async fn replaces_matched_items_with_their_collections() {
    let fx = Fixture::new().await;
    let movie = fx.movie("Predator", &["Action"]).await;
    let box_set = fx.collection("Arnold Movies", &[], &[movie]).await;
    assert_eq!(
        fx.filter(&mut action_list(&["Movie"]), &[movie]).await,
        [box_set]
    );
}

#[tokio::test]
async fn dedupes_items_sharing_a_collection() {
    let fx = Fixture::new().await;
    let predator = fx.movie("Predator", &["Action"]).await;
    let commando = fx.movie("Commando", &["Action"]).await;
    let box_set = fx
        .collection("Arnold Movies", &[], &[predator, commando])
        .await;
    assert_eq!(
        fx.filter(&mut action_list(&["Movie"]), &[predator, commando])
            .await,
        [box_set]
    );
}

#[tokio::test]
async fn items_in_no_collection_pass_through() {
    let fx = Fixture::new().await;
    let uncollected = fx.movie("Lone Ranger", &["Action"]).await;
    let collected = fx.movie("Predator", &["Action"]).await;
    let box_set = fx.collection("Zulu Box", &[], &[collected]).await;
    let result = fx
        .filter(&mut action_list(&["Movie"]), &[uncollected, collected])
        .await;
    // Name ascending: "Lone Ranger" before "Zulu Box".
    assert_eq!(result, [uncollected, box_set]);
    assert!(!result.contains(&collected));
}

/// A result that is already a collection is not collapsed into the
/// collection holding it.
#[tokio::test]
async fn container_results_pass_through_unchanged() {
    let fx = Fixture::new().await;
    let tagged = fx.collection("Curated Action", &["Action"], &[]).await;
    fx.collection("Everything Box", &[], &[tagged]).await;
    assert_eq!(
        fx.filter(&mut action_list(&["Movie", "Collection"]), &[tagged])
            .await,
        [tagged]
    );
}

/// An episode is never a direct member of a collection; its series is.
#[tokio::test]
async fn episodes_group_into_their_series_collection() {
    let fx = Fixture::new().await;
    let boxed_show = fx.item(BaseItemKind::Series, "Breaking Bad", |_| {}).await;
    let lone_show = fx.item(BaseItemKind::Series, "Firefly", |_| {}).await;
    let boxed = fx
        .episode_of(boxed_show, "Breaking Bad S01E01", &["Drama"])
        .await;
    let lone = fx.episode_of(lone_show, "Firefly S01E01", &["Drama"]).await;
    let box_set = fx.collection("Award Winners", &[], &[boxed_show]).await;
    let mut list = make_list(
        &["Episode"],
        vec![genre_block("Drama", None)],
        Options::default(),
    );
    let result = fx.filter(&mut list, &[boxed, lone]).await;
    assert_eq!(result, [box_set, lone]);
    assert!(!result.contains(&boxed));
}

/// The season arm of the series fallback, separate from the episode arm.
#[tokio::test]
async fn seasons_group_into_their_series_collection() {
    let fx = Fixture::new().await;
    let boxed_show = fx.item(BaseItemKind::Series, "Breaking Bad", |_| {}).await;
    let lone_show = fx.item(BaseItemKind::Series, "Firefly", |_| {}).await;
    let boxed = season_of(&fx, boxed_show, "Breaking Bad Season 1", &["Drama"]).await;
    let lone = season_of(&fx, lone_show, "Firefly Season 1", &["Drama"]).await;
    let box_set = fx.collection("Award Winners", &[], &[boxed_show]).await;
    let mut list = make_list(
        &["Season"],
        vec![genre_block("Drama", None)],
        Options::default(),
    );
    let result = fx.filter(&mut list, &[boxed, lone]).await;
    assert_eq!(result, [box_set, lone]);
    assert!(!result.contains(&boxed));
}

/// Direct membership only, though the rule needs depth 2 to match at all.
#[tokio::test]
async fn ignores_collection_search_depth() {
    let fx = Fixture::new().await;
    let movie = fx.movie("Predator", &["Action"]).await;
    let inner = fx.collection("Trilogy", &[], &[movie]).await;
    fx.collection("Franchise", &[], &[inner]).await;
    let mut list = make_list(
        &["Movie"],
        vec![block(vec![Expression {
            collection_search_depth: Some(2),
            ..Expression::new("Collections", "Contains", "Franchise")
        }])],
        Options::default(),
    );
    assert_eq!(fx.filter(&mut list, &[movie]).await, [inner]);
}

// ---- The self-reference guard ----

/// An item also in another collection emits that one only; an item whose
/// only collection is this list stays itself.
#[tokio::test]
async fn never_emits_the_lists_own_collection() {
    let fx = Fixture::new().await;
    let only_in_own = fx.movie("Commando", &["Action"]).await;
    let also_elsewhere = fx.movie("Predator", &["Action"]).await;
    let own = fx
        .collection(
            "Action Collection [Smart]",
            &[],
            &[only_in_own, also_elsewhere],
        )
        .await;
    let other = fx
        .collection("Manually Curated Action", &[], &[also_elsewhere])
        .await;
    let mut list = make_list(
        &["Movie"],
        vec![genre_block("Action", None)],
        Options {
            jellyfin_collection_id: Some(own),
            ..Options::default()
        },
    );
    let result = fx.filter(&mut list, &[only_in_own, also_elsewhere]).await;
    assert_eq!(result, [only_in_own, other]);
    assert!(!result.contains(&own));
}

/// Not just this list's own collection: any smart collection.
#[tokio::test]
async fn never_emits_another_smart_collection() {
    let fx = Fixture::new().await;
    let in_both = fx.movie("Predator", &["Action"]).await;
    let only_in_smart = fx.movie("Commando", &["Action"]).await;
    let curated = fx.collection("Predator Collection", &[], &[in_both]).await;
    let other_smart = fx
        .collection_tagged(
            "Unrelated Test List [Smart]",
            &[],
            &[in_both, only_in_smart],
            Some("some-other-list-id"),
        )
        .await;
    let result = fx
        .filter(&mut action_list(&["Movie"]), &[in_both, only_in_smart])
        .await;
    assert_eq!(result.len(), 2);
    assert!(result.contains(&curated));
    assert!(result.contains(&only_in_smart));
    assert!(!result.contains(&other_smart));
}

/// The second refresh: the list's own collection holds the episode, which
/// must not stop the fallback to the series' collection.
#[tokio::test]
async fn own_collection_does_not_shadow_the_series_fallback() {
    let fx = Fixture::new().await;
    let show = fx.item(BaseItemKind::Series, "Breaking Bad", |_| {}).await;
    let episode = fx.episode_of(show, "Breaking Bad S01E01", &["Drama"]).await;
    let own = fx
        .collection("Best Drama TV [Smart]", &[], &[episode])
        .await;
    let award_winners = fx.collection("Award Winners", &[], &[show]).await;
    let mut list = make_list(
        &["Episode"],
        vec![genre_block("Drama", None)],
        Options {
            jellyfin_collection_id: Some(own),
            ..Options::default()
        },
    );
    assert_eq!(fx.filter(&mut list, &[episode]).await, [award_winners]);
}

// ---- Inheritance ----

/// The per-group limits drop anything unmapped; the collection must have
/// taken its member's group (1), where it keeps its slot.
#[tokio::test]
async fn per_group_limits_collection_survives_in_its_members_group() {
    let fx = Fixture::new().await;
    let alpha = fx.movie("Alpha Action", &["Action"]).await;
    let beta = fx.movie("Beta Action", &["Action"]).await;
    let drama_movie = fx.movie("Drama Movie", &["Drama"]).await;
    let boxed_drama = fx.movie("The Notebook", &["Drama"]).await;
    let box_set = fx.collection("Zebra Box", &[], &[boxed_drama]).await;
    let mut list = make_list(
        &["Movie"],
        vec![genre_block("Action", Some(1)), genre_block("Drama", None)],
        Options::default(),
    );
    let result = fx
        .filter(&mut list, &[alpha, beta, drama_movie, boxed_drama])
        .await;
    assert_eq!(result.len(), 3);
    assert!(result.contains(&alpha));
    assert!(result.contains(&drama_movie));
    assert!(result.contains(&box_set));
    assert!(!result.contains(&boxed_drama));
}

// ---- Grouping precedes the limits ----

/// Four matches, two sharing a collection, and `MaxItems` 2: the collection
/// takes a slot and "Charlie Movie" is the one cut.
#[tokio::test]
async fn grouped_entries_count_toward_max_items() {
    let fx = Fixture::new().await;
    let boxed_first = fx.movie("Mike Movie", &["Action"]).await;
    let boxed_second = fx.movie("November Movie", &["Action"]).await;
    let survivor = fx.movie("Bravo Movie", &["Action"]).await;
    let cut = fx.movie("Charlie Movie", &["Action"]).await;
    let box_set = fx
        .collection("Alpha Box", &[], &[boxed_first, boxed_second])
        .await;
    let mut list = make_list(
        &["Movie"],
        vec![genre_block("Action", None)],
        Options {
            max_items: Some(2),
            ..Options::default()
        },
    );
    let result = fx
        .filter(&mut list, &[boxed_first, boxed_second, survivor, cut])
        .await;
    assert_eq!(result, [box_set, survivor]);
    assert!(!result.contains(&cut));
}

// ---- With match by members ----

/// The member-matched container is emitted as itself, the plain movie is
/// replaced by its collection.
#[tokio::test]
async fn coexists_with_match_by_members() {
    let fx = Fixture::new().await;
    let boxed_movie = fx.movie("Predator", &["Action"]).await;
    let plain_movie = fx.movie("Commando", &["Action"]).await;
    let member_box = fx.collection("Arnold Movies", &[], &[boxed_movie]).await;
    let other_box = fx.collection("Manually Curated", &[], &[plain_movie]).await;
    let mut list = make_list(
        &["Movie", "Collection"],
        vec![genre_block("Action", None)],
        Options {
            match_by_members: true,
            ..Options::default()
        },
    );
    let result = fx.filter(&mut list, &[plain_movie, member_box]).await;
    assert_eq!(result.len(), 2);
    assert!(result.contains(&member_box));
    assert!(result.contains(&other_box));
    assert!(!result.contains(&plain_movie));
}

#[tokio::test]
async fn toggle_off_leaves_matched_items_alone() {
    let fx = Fixture::new().await;
    let movie = fx.movie("Predator", &["Action"]).await;
    fx.collection("Arnold Movies", &[], &[movie]).await;
    let mut list = make_list(
        &["Movie"],
        vec![genre_block("Action", None)],
        Options {
            off: true,
            ..Options::default()
        },
    );
    assert_eq!(fx.filter(&mut list, &[movie]).await, [movie]);
}
