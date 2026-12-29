// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/AlternateVersionMatchingTests.cs`: with *match alternate versions*
//! a movie whose primary version fails the rules still comes in when one of
//! its versions passes, the version checked with its own file and stream
//! fields and the primary's metadata. The pool holds primaries only.
//!
//! Upstream has local versions (other files of the movie) and linked ones
//! (merged in Jellyfin); Ferrofin stores both alike, as rows naming the
//! primary in `PrimaryVersionId`, so `On_LinkedVersionsCountToo` runs the
//! same mechanism as the local case.
//!
//! Left out: `On_SimilarToComparingAudioLanguagesChecksVersions`, because
//! `SimilarTo` scoring is not ported yet; `VersionFields_AreAllRegisteredRuleFields`
//! and `WithVersionFields_TakesFileAndStreamFieldsFromTheVersionAndKeepsTheRest`
//! are in the field registry's and the operand's tests
//! (`version_fields_are_registered_and_in_the_version_groups`,
//! `version_fields_come_from_the_version_and_the_rest_from_the_primary`).

use std::collections::HashSet;

use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use rstest::rstest;
use uuid::Uuid;

use super::{Fixture, block, genres_of, playlist_dto, sorted};
use crate::smart_lists::factory::RefreshCache;
use crate::smart_lists::fields::FieldRequirements;
use crate::smart_lists::model::{Expression, ExpressionSet};
use crate::smart_lists::smart_list::SmartList;

fn movie_list(match_alternate_versions: bool, sets: Vec<ExpressionSet>) -> SmartList {
    let mut dto = playlist_dto(&["Movie"], sets);
    dto.common.match_alternate_versions = match_alternate_versions;
    SmartList::from_playlist(&dto).expect("list")
}

fn is_3d() -> Expression {
    Expression::new("Is3D", "Equal", "true")
}

/// A movie, or with `primary` one of its alternate versions.
async fn movie(
    fx: &Fixture,
    name: &str,
    is_3d: bool,
    genres: &[&str],
    primary: Option<Uuid>,
) -> Uuid {
    fx.item(BaseItemKind::Movie, name, |r| {
        r.genres = genres_of(genres);
        r.data = is_3d.then(|| r#"{"Video3DFormat":"MVC"}"#.to_owned());
        r.primary_version_id = primary.map(guid_to_db);
    })
    .await
}

#[tokio::test]
async fn off_checks_only_the_primary_version() {
    let fx = Fixture::new().await;
    let primary = movie(&fx, "Alita", false, &[], None).await;
    movie(&fx, "Alita", true, &[], Some(primary)).await;
    let result = fx
        .filter(
            &mut movie_list(false, vec![block(vec![is_3d()])]),
            &[primary],
        )
        .await;
    assert_eq!(result, Vec::<Uuid>::new());
}

#[tokio::test]
async fn on_adds_the_primary_when_a_local_version_matches() {
    let fx = Fixture::new().await;
    let primary = movie(&fx, "Alita", false, &[], None).await;
    let version = movie(&fx, "Alita", true, &[], Some(primary)).await;
    let flat = movie(&fx, "Flat Movie", false, &[], None).await;
    let native = movie(&fx, "Native 3D", true, &[], None).await;
    let result = fx
        .filter(
            &mut movie_list(true, vec![block(vec![is_3d()])]),
            &[primary, flat, native],
        )
        .await;
    assert_eq!(sorted(result.clone()), sorted(vec![primary, native]));
    assert!(!result.contains(&version));
}

#[tokio::test]
async fn on_linked_versions_count_too() {
    let fx = Fixture::new().await;
    let primary = movie(&fx, "Merged", false, &[], None).await;
    movie(&fx, "Merged", true, &[], Some(primary)).await;
    let result = fx
        .filter(
            &mut movie_list(true, vec![block(vec![is_3d()])]),
            &[primary],
        )
        .await;
    assert_eq!(result, [primary]);
}

/// A version the user cannot see is not checked: upstream checks a linked
/// version only when `IsVisibleStandalone(user)` (not an upstream case).
#[tokio::test]
async fn on_a_version_the_user_cannot_see_is_not_checked() {
    let fx = Fixture::new().await;
    let primary = movie(&fx, "Merged", false, &[], None).await;
    let version = movie(&fx, "Merged", true, &[], Some(primary)).await;
    fx.h.visibility
        .hidden
        .lock()
        .expect("hidden")
        .insert(version);
    let result = fx
        .filter(
            &mut movie_list(true, vec![block(vec![is_3d()])]),
            &[primary],
        )
        .await;
    assert_eq!(result, Vec::<Uuid>::new());
}

#[tokio::test]
async fn on_version_is_checked_with_the_primarys_metadata() {
    let fx = Fixture::new().await;
    // The 3D file carries no genres of its own, the movie does.
    let action = movie(&fx, "Action", false, &["Action"], None).await;
    movie(&fx, "Action", true, &[], Some(action)).await;
    // The 3D file claims Action, the movie is a drama.
    let drama = movie(&fx, "Drama", false, &["Drama"], None).await;
    movie(&fx, "Drama", true, &["Action"], Some(drama)).await;
    let mut list = movie_list(
        true,
        vec![block(vec![
            Expression::new("Genres", "Contains", "Action"),
            is_3d(),
        ])],
    );
    assert_eq!(fx.filter(&mut list, &[action, drama]).await, [action]);
}

#[tokio::test]
async fn on_group_tracking_records_the_groups_of_every_version() {
    let fx = Fixture::new().await;
    // The primary matches the genre group, only the 3D version the 3D group.
    let primary = movie(&fx, "Both", false, &["Action"], None).await;
    movie(&fx, "Both", true, &[], Some(primary)).await;
    let mut list = movie_list(
        true,
        vec![
            block(vec![is_3d()]),
            block(vec![Expression::new("Genres", "Contains", "Action")]),
        ],
    );
    list.track_rule_groups = true;
    assert_eq!(fx.filter(&mut list, &[primary]).await, [primary]);
    assert_eq!(list.item_group_mappings()[&primary], [0, 1]);
}

/// `Collections` is expensive, so the cheap `Is3D` rule runs alone in
/// phase 1 against the 2D primary.
#[tokio::test]
async fn on_two_phase_filtering_checks_the_versions_of_a_primary_that_fails_phase_1() {
    let fx = Fixture::new().await;
    let primary = movie(&fx, "Shelved", false, &[], None).await;
    movie(&fx, "Shelved", true, &[], Some(primary)).await;
    fx.collection("3D Shelf", &[], &[primary]).await;
    let rules = || {
        vec![block(vec![
            Expression::new("Collections", "Equal", "3D Shelf"),
            is_3d(),
        ])]
    };
    assert_eq!(
        fx.filter(&mut movie_list(false, rules()), &[primary]).await,
        Vec::<Uuid>::new()
    );
    assert_eq!(
        fx.filter(&mut movie_list(true, rules()), &[primary]).await,
        [primary]
    );
}

/// The prefilters query only primary versions, so a video with versions to
/// check survives the candidate set; without a version-field rule every
/// version gives the same result, so nothing is checked.
#[rstest]
#[case(true, true)]
#[case(false, false)]
#[tokio::test]
async fn filter_by_candidate_set_keeps_a_video_with_versions_only_when_a_rule_uses_a_version_field(
    #[case] version_rule: bool,
    #[case] kept: bool,
) {
    let fx = Fixture::new().await;
    let primary = movie(&fx, "Prefiltered", false, &[], None).await;
    movie(&fx, "Prefiltered", true, &[], Some(primary)).await;
    let rule = if version_rule {
        is_3d()
    } else {
        Expression::new("Genres", "Contains", "Action")
    };
    let mut list = movie_list(true, vec![block(vec![rule])]);
    let mut cache = RefreshCache::new();
    cache
        .load_rows(&fx.cx.services, &[primary])
        .await
        .expect("rows");
    list.prepare_alternate_version_matching(
        &[primary],
        &mut cache,
        &fx.cx.services,
        &FieldRequirements::default(),
        &[],
    )
    .await;
    let result = list.filter_by_candidate_set(&[primary], &HashSet::new(), &cache, "test");
    assert_eq!(result.contains(&primary), kept);
}
