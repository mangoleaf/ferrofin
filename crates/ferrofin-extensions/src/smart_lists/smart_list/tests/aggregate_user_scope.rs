// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/AggregateUserScopeTests.cs`: the "(all users)" sorts aggregate
//! over every user on the server, not just the users a list is shared
//! with, and a series' children are resolved for every sort that
//! aggregates containers, owner-scoped ones included.
//!
//! Left out: `ChildResolution_WithoutALibraryManager_DoesNotQuery`.
//! Upstream's cache can exist without a library manager, and then a miss
//! stays a miss; here the refresh cache always reads through the catalog,
//! so there is no such cache to test.

use chrono::{TimeZone, Utc};
use ferrofin_model::dto::UpdateUserItemDataDto;
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use super::{Fixture, playlist_dto};
use crate::smart_lists::factory::{RefreshCache, SortNeeds};
use crate::smart_lists::model::UserPlaylistMapping;
use crate::smart_lists::orders::{Order, OrderKind, SortCache, SortContext, SortKey};
use crate::smart_lists::smart_list::{SmartList, resolve_all_server_users};

async fn seed_play_count(fx: &Fixture, item: Uuid, user: Uuid, play_count: i32) {
    fx.h.play(
        user,
        item,
        UpdateUserItemDataDto {
            play_count: Some(play_count),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
}

/// What the orders read about `item`, for the list's user and `users`.
async fn sort_data(fx: &Fixture, item: Uuid, users: &[Uuid]) -> (RefreshCache, SortCache) {
    let mut cache = RefreshCache::new();
    cache
        .load_rows(&fx.cx.services, &[item])
        .await
        .expect("rows");
    let needs = SortNeeds {
        user_data: true,
        ..SortNeeds::default()
    };
    let sort = cache
        .sort_cache(&fx.cx.services, &[item], fx.user, users, needs)
        .await
        .expect("sort data");
    (cache, sort)
}

fn play_count(
    order: &Order,
    item: Uuid,
    user: Uuid,
    cache: &RefreshCache,
    sort: &SortCache,
) -> i64 {
    let context = SortContext {
        user: Some(user),
        data: Some(sort),
    };
    let key = order.sort_key(cache.row(item).expect("row"), &context, None);
    assert!(matches!(key, SortKey::Tuple(_)), "a composite key");
    match key.simplified() {
        SortKey::Int(count) => count,
        other => panic!("not a play count: {other:?}"),
    }
}

/// A list mapped to the list's user only.
fn list_mapped_only_to(fx: &Fixture, order: Order) -> SmartList {
    let mut dto = playlist_dto(&[], vec![]);
    dto.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: fx.user.simple().to_string(),
        jellyfin_playlist_id: None,
    }]);
    let mut list = SmartList::from_playlist(&dto).expect("list");
    list.orders = vec![order];
    list
}

#[tokio::test]
async fn all_users_order_aggregates_every_server_user_even_ones_not_shared_with_the_list() {
    let fx = Fixture::new().await;
    let movie = fx.movie("Movie", &[]).await;
    seed_play_count(&fx, movie, fx.user, 3).await;
    seed_play_count(&fx, movie, fx.other, 5).await;
    let mut list = list_mapped_only_to(&fx, Order::new(OrderKind::PlayCountTotal, false));
    let users = list
        .configure_aggregate_user_orders(fx.user, fx.h.users.as_ref())
        .await;
    assert_eq!(users.len(), 2, "the other user is not shared but counts");
    let (cache, sort) = sort_data(&fx, movie, &users).await;
    assert_eq!(
        play_count(&list.orders[0], movie, fx.user, &cache, &sort),
        8
    );
}

/// The server reports no users (or cannot be read): the current user alone.
#[test]
fn all_users_order_without_resolvable_server_users_falls_back_to_the_current_user() {
    let current = Uuid::new_v4();
    assert_eq!(
        resolve_all_server_users(Ok(Vec::new()), current, "list"),
        [current]
    );
    assert_eq!(
        resolve_all_server_users(Err(ServiceError::NotFound("users".into())), current, "list"),
        [current]
    );
}

#[tokio::test]
async fn all_users_order_without_resolvable_server_users_ranks_by_the_current_user() {
    let fx = Fixture::new().await;
    let movie = fx.movie("Movie", &[]).await;
    seed_play_count(&fx, movie, fx.user, 3).await;
    seed_play_count(&fx, movie, fx.other, 5).await;
    let mut order = Order::new(OrderKind::PlayCountTotal, false);
    order.set_aggregate_users(&resolve_all_server_users(Ok(Vec::new()), fx.user, "list"));
    let (cache, sort) = sort_data(&fx, movie, &[fx.user]).await;
    assert_eq!(play_count(&order, movie, fx.user, &cache, &sort), 3);
}

/// The owner-scoped sorts aggregate a series' children from the same data
/// the all-users sorts use, with no all-users order involved.
#[tokio::test]
async fn owner_play_count_resolves_series_children_on_demand_with_no_aggregate_order_involved() {
    let fx = Fixture::new().await;
    let (series, episodes) = fx.series("Show", 1).await;
    seed_play_count(&fx, episodes[0], fx.user, 6).await;
    let (cache, sort) = sort_data(&fx, series, &[]).await;
    assert_eq!(sort.aggregation_children[&series], episodes);
    let order = Order::new(OrderKind::PlayCount, false);
    assert_eq!(play_count(&order, series, fx.user, &cache, &sort), 6);
}

#[tokio::test]
async fn owner_last_played_resolves_series_children_on_demand_with_no_aggregate_order_involved() {
    let fx = Fixture::new().await;
    let (series, episodes) = fx.series("Show", 1).await;
    let played = Utc
        .with_ymd_and_hms(2024, 3, 2, 0, 0, 0)
        .single()
        .expect("date");
    fx.h.play(
        fx.user,
        episodes[0],
        UpdateUserItemDataDto {
            played: Some(true),
            last_played_date: Some(played),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
    let (cache, sort) = sort_data(&fx, series, &[]).await;
    let context = SortContext {
        user: Some(fx.user),
        data: Some(&sort),
    };
    let key = Order::new(OrderKind::LastPlayed, false).sort_key(
        cache.row(series).expect("row"),
        &context,
        None,
    );
    assert_eq!(key, SortKey::Date(played));
}

#[tokio::test]
async fn all_users_play_count_sums_every_users_count_over_a_containers_children() {
    let fx = Fixture::new().await;
    let (series, episodes) = fx.series("Show", 1).await;
    seed_play_count(&fx, episodes[0], fx.user, 2).await;
    seed_play_count(&fx, episodes[0], fx.other, 4).await;
    let mut list = list_mapped_only_to(&fx, Order::new(OrderKind::PlayCountTotal, false));
    let users = list
        .configure_aggregate_user_orders(fx.user, fx.h.users.as_ref())
        .await;
    let (cache, sort) = sort_data(&fx, series, &users).await;
    // One shared, visibility-unfiltered child list; each user's own data on it.
    assert_eq!(
        play_count(&list.orders[0], series, fx.user, &cache, &sort),
        6
    );
    assert_eq!(sort.aggregation_children.len(), 1);
}
