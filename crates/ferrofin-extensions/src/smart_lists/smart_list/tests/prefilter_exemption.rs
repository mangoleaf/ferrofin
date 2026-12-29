// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/QueryEngine/PrefilterExemptionTests.cs`: the items
//! `FilterByCandidateSet` keeps whatever the candidate set says. Extras
//! enter pools through their owners, so a candidate query never returns
//! them; series must survive whenever `Collections` rules are present.
//! Every case is transliterated; upstream's null item is an id without a
//! row here.

use std::collections::HashSet;

use ferrofin_model::data::BaseItemKind;
use uuid::Uuid;

use super::{Fixture, block, playlist_dto};
use crate::smart_lists::factory::RefreshCache;
use crate::smart_lists::model::{Expression, ExpressionSet};
use crate::smart_lists::smart_list::SmartList;

fn list(sets: Vec<ExpressionSet>) -> SmartList {
    let mut dto = playlist_dto(&[], vec![]);
    dto.common.id = Some("prefilter-exemption-test".into());
    let mut list = SmartList::from_playlist(&dto).expect("list");
    if !sets.is_empty() {
        list.expression_sets = sets;
    }
    list
}

fn set(member: &str) -> ExpressionSet {
    block(vec![Expression::new(member, "Equal", "x")])
}

async fn kept(fx: &Fixture, list: &SmartList, items: &[Uuid], candidates: &[Uuid]) -> Vec<Uuid> {
    let mut cache = RefreshCache::new();
    cache.load_rows(&fx.cx.services, items).await.expect("rows");
    let candidates: HashSet<Uuid> = candidates.iter().copied().collect();
    list.filter_by_candidate_set(items, &candidates, &cache, "test")
}

#[tokio::test]
async fn candidate_membership_decides_ordinary_items() {
    let fx = Fixture::new().await;
    let kept_movie = fx.movie("in-set", &[]).await;
    let dropped = fx.movie("outside-set", &[]).await;
    let list = list(vec![set("Directors")]);
    assert_eq!(
        kept(&fx, &list, &[kept_movie, dropped], &[kept_movie]).await,
        [kept_movie]
    );
}

#[tokio::test]
async fn extra_outside_candidate_set_is_always_kept() {
    let fx = Fixture::new().await;
    let extra = fx
        .item(BaseItemKind::Video, "trailer", |r| r.extra_type = Some(2))
        .await;
    let list = list(vec![set("Directors")]);
    assert_eq!(kept(&fx, &list, &[extra], &[]).await, [extra]);
}

#[tokio::test]
async fn series_outside_candidate_set_is_kept_when_collections_rules_present() {
    let fx = Fixture::new().await;
    let series = fx.item(BaseItemKind::Series, "series", |_| {}).await;
    let list = list(vec![set("Collections"), set("Directors")]);
    assert_eq!(kept(&fx, &list, &[series], &[]).await, [series]);
}

#[tokio::test]
async fn series_outside_candidate_set_is_dropped_without_collections_rules() {
    let fx = Fixture::new().await;
    let series = fx.item(BaseItemKind::Series, "series", |_| {}).await;
    let list = list(vec![set("Directors")]);
    assert_eq!(kept(&fx, &list, &[series], &[]).await, Vec::<Uuid>::new());
}

#[tokio::test]
async fn series_inside_candidate_set_is_kept_without_collections_rules() {
    let fx = Fixture::new().await;
    let series = fx.item(BaseItemKind::Series, "series", |_| {}).await;
    let list = list(vec![set("Directors")]);
    assert_eq!(kept(&fx, &list, &[series], &[series]).await, [series]);
}

#[tokio::test]
async fn null_items_are_skipped() {
    let fx = Fixture::new().await;
    let kept_movie = fx.movie("in-set", &[]).await;
    let missing = Uuid::new_v4();
    let list = list(vec![set("Directors")]);
    assert_eq!(
        kept(&fx, &list, &[missing, kept_movie], &[kept_movie, missing]).await,
        [kept_movie]
    );
}

/// Containers are outside the prefilters' contract (upstream's
/// `IsPrefilterExempt` third arm, which no upstream test covers).
#[tokio::test]
async fn containers_outside_candidate_set_are_kept() {
    let fx = Fixture::new().await;
    let box_set = fx.collection("Box", &[], &[]).await;
    let playlist = fx.playlist("Mix", &[]).await;
    let list = list(vec![set("Directors")]);
    assert_eq!(
        kept(&fx, &list, &[box_set, playlist], &[]).await,
        [box_set, playlist]
    );
}
