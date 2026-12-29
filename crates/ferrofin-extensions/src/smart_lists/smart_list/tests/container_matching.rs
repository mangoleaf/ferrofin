// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/ContainerMatchingTests.cs`: the container media types
//! (Collection, Playlist). With *match by members* off a container matches
//! on its own metadata; on, it comes in when at least one member passes the
//! whole rule pipeline. Either way a list never holds its own container.
//!
//! Left out: `MatchByMembers_SimilarToReferenceInsideACandidateContainerIsFound`
//! and `MatchByMembers_SimilarToBlockAndPlainBlockEachMatchTheirOwnContainers`,
//! because `SimilarTo` scoring is not ported yet; and
//! `MatchByMembers_RuleBlockOrder_PlacesContainersInTheirMembersBlock`,
//! because the rule-block order is not ported yet (the per-group-limit case
//! below checks the same inherited mapping).

use ferrofin_traits::smart_lists::CatalogPerson;
use rstest::rstest;
use uuid::Uuid;

use super::{Fixture, block, collection_dto, genre_block};
use crate::smart_lists::engine;
use crate::smart_lists::model::{Expression, ExpressionSet};
use crate::smart_lists::name_formatter::NameAffixes;
use crate::smart_lists::smart_list::SmartList;

/// A smart collection over `media_types` with `sets`.
fn make_list(
    media_types: &[&str],
    match_by_members: bool,
    sets: Vec<ExpressionSet>,
    jellyfin_collection_id: Option<Uuid>,
) -> SmartList {
    let mut dto = collection_dto(media_types, sets);
    dto.common.match_by_members = match_by_members;
    dto.jellyfin_collection_id = jellyfin_collection_id.map(|id| id.to_string());
    SmartList::from_collection(&dto).expect("list")
}

fn action_list(media_types: &[&str], match_by_members: bool) -> SmartList {
    make_list(
        media_types,
        match_by_members,
        vec![genre_block("Action", None)],
        None,
    )
}

fn seed_actors(fx: &Fixture, item: Uuid, actors: &[&str]) {
    fx.h.catalog.people.lock().expect("people").insert(
        item,
        actors
            .iter()
            .map(|name| CatalogPerson {
                name: (*name).to_owned(),
                person_type: Some("Actor".into()),
                role: None,
            })
            .collect(),
    );
}

async fn movie_from_year(fx: &Fixture, name: &str, year: i64) -> Uuid {
    fx.item(ferrofin_model::data::BaseItemKind::Movie, name, |r| {
        r.production_year = Some(year);
    })
    .await
}

// ---- Match by members on: member matches project onto their container ----

#[tokio::test]
async fn match_by_members_includes_a_container_when_at_least_one_member_passes() {
    let fx = Fixture::new().await;
    let predator = fx.movie("Predator", &["Action"]).await;
    let twins = fx.movie("Twins", &["Comedy"]).await;
    let notebook = fx.movie("The Notebook", &["Drama"]).await;
    let action_box = fx
        .collection("Arnold Movies", &[], &[predator, twins])
        .await;
    let drama_box = fx.collection("Sad Movies", &[], &[notebook]).await;
    let mut list = action_list(&["Collection"], true);
    assert_eq!(
        fx.filter(&mut list, &[action_box, drama_box]).await,
        [action_box]
    );
}

#[tokio::test]
async fn match_by_members_never_includes_the_lists_own_container() {
    let fx = Fixture::new().await;
    let commando = fx.movie("Commando", &["Action"]).await;
    let predator = fx.movie("Predator", &["Action"]).await;
    let own = fx
        .collection("Action Collection [Smart]", &[], &[commando])
        .await;
    let other = fx
        .collection("Manually Curated Action", &[], &[predator])
        .await;
    let mut list = make_list(
        &["Collection"],
        true,
        vec![genre_block("Action", None)],
        Some(own),
    );
    assert_eq!(fx.filter(&mut list, &[own, other]).await, [other]);
}

#[tokio::test]
async fn match_by_members_mixed_list_returns_matched_items_and_their_containers_without_duplicates()
{
    let fx = Fixture::new().await;
    let action_movie = fx.movie("Predator", &["Action"]).await;
    let drama_movie = fx.movie("The Notebook", &["Drama"]).await;
    let box_set = fx.collection("Arnold Movies", &[], &[action_movie]).await;
    let mut list = action_list(&["Movie", "Collection"], true);
    let result = fx
        .filter(&mut list, &[action_movie, drama_movie, box_set])
        .await;
    assert_eq!(result.len(), 2);
    assert!(result.contains(&action_movie) && result.contains(&box_set));
}

// ---- Match by members off: containers match on their own metadata ----

#[tokio::test]
async fn match_by_members_off_matches_containers_on_their_own_metadata_and_ignores_members() {
    let fx = Fixture::new().await;
    let notebook = fx.movie("The Notebook", &["Drama"]).await;
    let predator = fx.movie("Predator", &["Action"]).await;
    let tagged_action = fx.collection("Box A", &["Action"], &[notebook]).await;
    let tagged_drama = fx.collection("Box B", &["Drama"], &[predator]).await;
    let mut list = action_list(&["Collection"], false);
    assert_eq!(
        fx.filter(&mut list, &[tagged_action, tagged_drama]).await,
        [tagged_action]
    );
}

#[tokio::test]
async fn match_by_members_off_never_includes_the_lists_own_container() {
    let fx = Fixture::new().await;
    let own = fx
        .collection("Action Collection [Smart]", &["Action"], &[])
        .await;
    let other = fx
        .collection("Manually Curated Action", &["Action"], &[])
        .await;
    let mut list = make_list(
        &["Collection"],
        false,
        vec![genre_block("Action", None)],
        Some(own),
    );
    assert_eq!(fx.filter(&mut list, &[own, other]).await, [other]);
}

// ---- Name + Equal container fallback ----

/// Without a configuration the default "[Smart]" suffix is stripped.
#[rstest]
#[case("Arnold [Smart]", "Collection", "Arnold", true)]
#[case("Arnold [Smart]", "Playlist", "Arnold", true)]
#[case("Arnold [Smart]", "Movie", "Arnold", false)]
#[case("Arnold", "Movie", "Arnold", true)]
#[case("Arnold", "Collection", "Terminator", false)]
fn name_equals_with_container_base_name_strips_the_prefix_suffix_for_containers_only(
    #[case] name: &str,
    #[case] item_type: &str,
    #[case] target: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        engine::name_equals_with_container_base_name(
            name,
            item_type,
            target,
            &NameAffixes::default()
        ),
        expected
    );
}

// ---- Match by members on: AND within a group holds per member ----

/// "Actors contains Arnold AND year < 1990": one member must pass the whole
/// group. Actors is expensive and the year cheap, so the members run
/// through both phases.
#[tokio::test]
async fn match_by_members_all_rules_of_a_group_must_pass_on_the_same_member() {
    let fx = Fixture::new().await;
    let terminator = movie_from_year(&fx, "The Terminator", 1984).await;
    let escape_plan = movie_from_year(&fx, "Escape Plan", 2013).await;
    let rocky = movie_from_year(&fx, "Rocky", 1976).await;
    let classics = fx.collection("Arnold Classics", &[], &[terminator]).await;
    let mixed = fx.collection("Mixed Bag", &[], &[escape_plan, rocky]).await;
    seed_actors(&fx, terminator, &["Arnold Schwarzenegger"]);
    seed_actors(
        &fx,
        escape_plan,
        &["Arnold Schwarzenegger", "Sylvester Stallone"],
    );
    seed_actors(&fx, rocky, &["Sylvester Stallone"]);
    let mut list = make_list(
        &["Collection"],
        true,
        vec![block(vec![
            Expression::new("Actors", "Contains", "Arnold Schwarzenegger"),
            Expression::new("ProductionYear", "LessThan", "1990"),
        ])],
        None,
    );
    assert_eq!(fx.filter(&mut list, &[classics, mixed]).await, [classics]);
}

/// "Genres NotContains Horror" keeps its per-item meaning: at least one
/// member is not horror.
#[tokio::test]
async fn match_by_members_negative_operator_keeps_its_item_meaning_some_member_lacks_the_value() {
    let fx = Fixture::new().await;
    let it = fx.movie("It", &["Horror"]).await;
    let saw = fx.movie("Saw", &["Horror"]).await;
    let scream = fx.movie("Scream", &["Horror"]).await;
    let clue = fx.movie("Clue", &["Comedy"]).await;
    let all_horror = fx.collection("Wall To Wall Horror", &[], &[it, saw]).await;
    let mostly_horror = fx.collection("Mostly Horror", &[], &[scream, clue]).await;
    let mut list = make_list(
        &["Collection"],
        true,
        vec![block(vec![Expression::new(
            "Genres",
            "NotContains",
            "Horror",
        )])],
        None,
    );
    assert_eq!(
        fx.filter(&mut list, &[all_horror, mostly_horror]).await,
        [mostly_horror]
    );
}

// ---- Match by members off: own metadata only ----

#[tokio::test]
async fn match_by_members_off_matches_containers_by_their_own_name() {
    let fx = Fixture::new().await;
    let arnold = fx.collection("Arnold Movies", &[], &[]).await;
    let stallone = fx.collection("Stallone Movies", &[], &[]).await;
    let mut list = make_list(
        &["Collection"],
        false,
        vec![block(vec![Expression::new("Name", "Contains", "Arnold")])],
        None,
    );
    assert_eq!(fx.filter(&mut list, &[arnold, stallone]).await, [arnold]);
}

/// People are never rolled up onto a box set, so with the toggle off a
/// people rule matches nothing even when a member has the actor.
#[tokio::test]
async fn match_by_members_off_people_rule_matches_nothing_against_a_bare_box_set() {
    let fx = Fixture::new().await;
    let member = fx.movie("Predator", &["Action"]).await;
    let box_set = fx.collection("Arnold Movies", &[], &[member]).await;
    seed_actors(&fx, member, &["Arnold Schwarzenegger"]);
    seed_actors(&fx, box_set, &[]);
    let mut list = make_list(
        &["Collection"],
        false,
        vec![block(vec![Expression::new(
            "Actors",
            "Contains",
            "Arnold Schwarzenegger",
        )])],
        None,
    );
    assert_eq!(fx.filter(&mut list, &[box_set]).await, Vec::<Uuid>::new());
}

// ---- Group tracking: containers take their passing members' groups ----

/// The per-group limits drop anything unmapped; the container must land in
/// its member's group (1), where it keeps its slot.
#[tokio::test]
async fn match_by_members_per_group_limits_containers_survive_in_their_mapped_group() {
    let fx = Fixture::new().await;
    let alpha = fx.movie("Alpha Action", &["Action"]).await;
    let beta = fx.movie("Beta Action", &["Action"]).await;
    let drama_movie = fx.movie("Drama Movie", &["Drama"]).await;
    let notebook = fx.movie("The Notebook", &["Drama"]).await;
    let box_set = fx.collection("Zebra Box", &[], &[notebook]).await;
    let mut list = make_list(
        &["Movie", "Collection"],
        true,
        vec![genre_block("Action", Some(1)), genre_block("Drama", None)],
        None,
    );
    let result = fx
        .filter(&mut list, &[alpha, beta, drama_movie, box_set])
        .await;
    assert_eq!(result.len(), 3);
    assert!(result.contains(&alpha));
    assert!(result.contains(&drama_movie));
    assert!(result.contains(&box_set));
}

// ---- Playlist containers ----

#[tokio::test]
async fn match_by_members_playlist_containers_match_by_their_members() {
    let fx = Fixture::new().await;
    let predator = fx.movie("Predator", &["Action"]).await;
    let notebook = fx.movie("The Notebook", &["Drama"]).await;
    let action_mix = fx.playlist("Action Mix", &[predator]).await;
    let chill_mix = fx.playlist("Chill Mix", &[notebook]).await;
    let mut list = action_list(&["Playlist"], true);
    assert_eq!(
        fx.filter(&mut list, &[action_mix, chill_mix]).await,
        [action_mix]
    );
}

#[tokio::test]
async fn match_by_members_off_playlist_containers_match_by_their_own_name() {
    let fx = Fixture::new().await;
    let action_mix = fx.playlist("Action Mix", &[]).await;
    let chill_mix = fx.playlist("Chill Mix", &[]).await;
    let mut list = make_list(
        &["Playlist"],
        false,
        vec![block(vec![Expression::new("Name", "Contains", "Action")])],
        None,
    );
    assert_eq!(
        fx.filter(&mut list, &[action_mix, chill_mix]).await,
        [action_mix]
    );
}
