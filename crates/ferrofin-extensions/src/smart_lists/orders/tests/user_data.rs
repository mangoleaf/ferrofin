// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/Orders/UserDataOrderTests.cs`, transliterated: the play count and
//! last played orders, per user, with their missing-data states and
//! container aggregation.
//!
//! Upstream seeds a `RefreshCache` and passes `ThrowingUserData` so a cache
//! miss fails loudly; here the sort reads only the [`SortCache`], so every
//! test runs against it. `SeedNoUserData` (the negative cache) is no entry.
//! A null `IUserDataManager` is a context without data, a null refresh
//! cache with an answering manager is a cache holding that row.
//!
//! Left out:
//! - The `CapturingLogger` assertions of the two `…NullUserDataManager_OrderBy…`
//!   tests (a warning was logged); the unsorted result is still asserted.
//! - `GetLastPlayedDateFromUserData_ObjectWithNoSuchProperty_ReturnsMinValue`:
//!   upstream reads the date by reflection; [`SortUserData`] always has it.
//! - `GetAggregateLastPlayedDate_NullRefreshCache_ReturnsNull` runs against an
//!   empty cache: the Rust function takes the data, never a null one.

use rstest::rstest;

use super::*;

/// The list's user and a second viewer.
struct Users {
    owner: Uuid,
    other: Uuid,
}

fn users() -> Users {
    Users {
        owner: Uuid::new_v4(),
        other: Uuid::new_v4(),
    }
}

fn seed_play_count(cache: &mut SortCache, row: &BaseItemEntity, user: Uuid, play_count: i32) {
    cache.user_data.insert(
        (id_of(row), user),
        SortUserData {
            play_count,
            last_played_date: None,
        },
    );
}

/// `TestItems.SeedUserData`: a row with the given last play (and the
/// default play count).
fn seed_user_data(
    cache: &mut SortCache,
    row: &BaseItemEntity,
    user: Uuid,
    last_played: Option<DateTime<Utc>>,
) {
    cache.user_data.insert(
        (id_of(row), user),
        SortUserData {
            play_count: 0,
            last_played_date: last_played,
        },
    );
}

fn aggregate(cache: &mut SortCache, container: &BaseItemEntity, children: &[&BaseItemEntity]) {
    cache.aggregation_children.insert(
        id_of(container),
        children.iter().map(|c| id_of(c)).collect(),
    );
}

fn show(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Series, name)
}

fn season_of(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Season, name)
}

/// The play count a key's first level holds.
fn play_count_key(order: &Order, row: &BaseItemEntity, context: &SortContext<'_>) -> i32 {
    let key = order.sort_key(row, context, None);
    assert!(matches!(key, SortKey::Tuple(_)), "a composite key");
    match key.simplified() {
        SortKey::Int(count) => i32::try_from(count).expect("an int play count"),
        other => panic!("not a play count: {other:?}"),
    }
}

fn last_played_key(
    order: &Order,
    row: &BaseItemEntity,
    context: &SortContext<'_>,
) -> DateTime<Utc> {
    match order.sort_key(row, context, None) {
        SortKey::Date(date) => date,
        other => panic!("not a date: {other:?}"),
    }
}

fn by_order_by(
    order: &Order,
    items: &[&BaseItemEntity],
    user: Uuid,
    cache: &SortCache,
) -> Vec<String> {
    names(&order.order_by(items, &context(user, cache)))
}

fn by_key(
    order: &Order,
    items: &[&BaseItemEntity],
    user: Uuid,
    cache: &SortCache,
    descending: bool,
) -> Vec<String> {
    names(&sort_by_key(
        order,
        items,
        &context(user, cache),
        descending,
    ))
}

fn play_count_order(descending: bool) -> Order {
    order(if descending {
        "PlayCount (owner) Descending"
    } else {
        "PlayCount (owner) Ascending"
    })
}

fn last_played_order(descending: bool) -> Order {
    order(if descending {
        "LastPlayed (owner) Descending"
    } else {
        "LastPlayed (owner) Ascending"
    })
}

// ---- PlayCountOrder / PlayCountOrderDesc ----

#[rstest]
#[case(false, &["Low", "Mid", "High"])]
#[case(true, &["High", "Mid", "Low"])]
fn play_count_order_by_sorts_by_play_count(#[case] descending: bool, #[case] expected: &[&str]) {
    let u = users();
    let mut cache = SortCache::default();
    let high = movie("High");
    let low = movie("Low");
    let mid = movie("Mid");
    seed_play_count(&mut cache, &high, u.owner, 9);
    seed_play_count(&mut cache, &low, u.owner, 1);
    seed_play_count(&mut cache, &mid, u.owner, 4);
    let sorted = by_order_by(
        &play_count_order(descending),
        &[&high, &low, &mid],
        u.owner,
        &cache,
    );
    assert_eq!(sorted, expected);
}

#[rstest]
#[case(false)]
#[case(true)]
fn play_count_order_by_and_sort_key_agree_for_distinct_values(#[case] descending: bool) {
    let u = users();
    let mut cache = SortCache::default();
    let never = movie("Never");
    let low = movie("Low");
    let mid = movie("Mid");
    let high = movie("High");
    seed_play_count(&mut cache, &low, u.owner, 2);
    seed_play_count(&mut cache, &mid, u.owner, 5);
    seed_play_count(&mut cache, &high, u.owner, 9);
    let items = [&high, &never, &mid, &low];
    let order = play_count_order(descending);
    assert_eq!(
        by_order_by(&order, &items, u.owner, &cache),
        by_key(&order, &items, u.owner, &cache, descending)
    );
}

#[rstest]
#[case(false)]
#[case(true)]
fn play_count_order_by_and_sort_key_agree_on_ties_via_date_created(#[case] descending: bool) {
    let u = users();
    let mut cache = SortCache::default();
    let older = BaseItemEntity {
        date_created: Some(utc(2020, 1, 1)),
        ..movie("Older")
    };
    let newer = BaseItemEntity {
        date_created: Some(utc(2024, 1, 1)),
        ..movie("Newer")
    };
    seed_play_count(&mut cache, &older, u.owner, 3);
    seed_play_count(&mut cache, &newer, u.owner, 3);
    // Insertion order is the reverse of the DateCreated order.
    let items = [&newer, &older];
    let order = play_count_order(descending);
    let via_order_by = by_order_by(&order, &items, u.owner, &cache);
    let via_key = by_key(&order, &items, u.owner, &cache, descending);
    assert_eq!(via_order_by, via_key);
    let expected: &[&str] = if descending {
        &["Newer", "Older"]
    } else {
        &["Older", "Newer"]
    };
    assert_eq!(via_order_by, expected);
}

#[test]
fn play_count_key_primary_value_is_the_play_count_alone() {
    let u = users();
    let mut cache = SortCache::default();
    let older = BaseItemEntity {
        date_created: Some(utc(2020, 1, 1)),
        ..movie("Older")
    };
    let newer = BaseItemEntity {
        date_created: Some(utc(2024, 1, 1)),
        ..movie("Newer")
    };
    seed_play_count(&mut cache, &older, u.owner, 3);
    seed_play_count(&mut cache, &newer, u.owner, 3);
    let sort = play_count_order(false);
    let ctx = context(u.owner, &cache);
    let first = sort.sort_key(&older, &ctx, None);
    let second = sort.sort_key(&newer, &ctx, None);
    // Equal once reduced, so a secondary sort can win...
    assert_eq!(
        first
            .clone()
            .simplified()
            .compare(&second.clone().simplified()),
        Ordering::Equal
    );
    // ...while the full keys differ, so a final play-count sort is deterministic.
    assert_ne!(first.compare(&second), Ordering::Equal);
}

#[test]
fn play_count_descending_key_is_the_ascending_key() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("X");
    seed_play_count(&mut cache, &item, u.owner, 4);
    let ctx = context(u.owner, &cache);
    assert_eq!(play_count_key(&play_count_order(false), &item, &ctx), 4);
    assert_eq!(play_count_key(&play_count_order(true), &item, &ctx), 4);
}

#[rstest]
#[case(false, &["NeverPlayed", "Low", "High"])]
#[case(true, &["High", "Low", "NeverPlayed"])]
fn play_count_unwatched_items_sort_first_ascending_and_last_descending(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let u = users();
    let mut cache = SortCache::default();
    let never = movie("NeverPlayed");
    let low = movie("Low");
    let high = movie("High");
    seed_play_count(&mut cache, &low, u.owner, 2);
    seed_play_count(&mut cache, &high, u.owner, 8);
    let sorted = by_order_by(
        &play_count_order(descending),
        &[&high, &never, &low],
        u.owner,
        &cache,
    );
    assert_eq!(sorted, expected);
}

#[test]
fn play_count_key_of_one_item_differs_per_user() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Shared");
    seed_play_count(&mut cache, &item, u.owner, 2);
    seed_play_count(&mut cache, &item, u.other, 9);
    let order = play_count_order(false);
    assert_eq!(play_count_key(&order, &item, &context(u.owner, &cache)), 2);
    assert_eq!(play_count_key(&order, &item, &context(u.other, &cache)), 9);
}

#[test]
fn play_count_total_key_sums_the_configured_users() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Shared");
    seed_play_count(&mut cache, &item, u.owner, 3);
    seed_play_count(&mut cache, &item, u.other, 8);
    let mut total = order("PlayCount (all users) Ascending");
    total.set_aggregate_users(&[u.owner, u.other]);
    assert_eq!(play_count_key(&total, &item, &context(u.owner, &cache)), 11);
}

#[test]
fn play_count_total_key_without_configured_users_is_the_owners() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Fallback");
    seed_play_count(&mut cache, &item, u.owner, 4);
    seed_play_count(&mut cache, &item, u.other, 20);
    let total = order("PlayCount (all users) Ascending");
    assert_eq!(play_count_key(&total, &item, &context(u.owner, &cache)), 4);
}

// ---- PlayCount: missing-data states ----

#[test]
fn play_count_of_a_default_row_is_zero() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("DefaultRow");
    seed_user_data(&mut cache, &item, u.owner, None);
    assert_eq!(
        play_count_key(&play_count_order(false), &item, &context(u.owner, &cache)),
        0
    );
}

#[test]
fn play_count_without_a_row_is_zero() {
    let u = users();
    let cache = SortCache::default();
    let item = movie("NoRow");
    assert_eq!(
        play_count_key(&play_count_order(false), &item, &context(u.owner, &cache)),
        0
    );
}

#[test]
fn play_count_key_without_user_data_is_zero() {
    let u = users();
    let item = movie("NullManager");
    let ctx = SortContext {
        user: Some(u.owner),
        data: None,
    };
    assert_eq!(play_count_key(&play_count_order(false), &item, &ctx), 0);
}

#[test]
fn play_count_order_by_without_user_data_leaves_the_items_unsorted() {
    let u = users();
    let b = movie("B");
    let a = movie("A"); // out of both name and play count order
    let ctx = SortContext {
        user: Some(u.owner),
        data: None,
    };
    let result = names(&play_count_order(false).order_by(&[&b, &a], &ctx));
    assert_eq!(result, ["B", "A"]);
}

#[test]
fn play_count_reads_the_row_the_refresh_loaded() {
    // Upstream: a null refresh cache falls back to the manager directly.
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("NoCache");
    seed_play_count(&mut cache, &item, u.owner, 6);
    assert_eq!(play_count_for_user(&item, u.owner, Some(&cache)), 6);
}

// ---- PlayCount: container aggregation ----

#[rstest]
#[case(BaseItemKind::Season)]
#[case(BaseItemKind::MusicAlbum)]
fn play_count_of_season_and_album_is_the_minimum_over_cached_children(#[case] kind: BaseItemKind) {
    let u = users();
    let mut cache = SortCache::default();
    let low_child = episode("Low Child", Some(1), Some(1));
    let high_child = episode("High Child", Some(1), Some(2));
    seed_play_count(&mut cache, &low_child, u.owner, 2);
    seed_play_count(&mut cache, &high_child, u.owner, 9);
    let container = row(kind, "Aggregate");
    aggregate(&mut cache, &container, &[&low_child, &high_child]);
    assert_eq!(play_count_for_user(&container, u.owner, Some(&cache)), 2);
}

#[test]
fn play_count_of_a_series_aggregates_over_its_cached_episodes() {
    let u = users();
    let mut cache = SortCache::default();
    let series = show("Aggregate Series");
    let child = episode("Aggregate Series S01E01", Some(1), Some(1));
    seed_play_count(&mut cache, &child, u.owner, 7);
    aggregate(&mut cache, &series, &[&child]);
    assert_eq!(play_count_for_user(&series, u.owner, Some(&cache)), 7);
}

#[test]
fn play_count_of_a_series_is_the_minimum_not_the_max_or_sum() {
    let u = users();
    let mut cache = SortCache::default();
    let series = show("Partly Watched Series");
    let watched = episode("Watched", Some(1), Some(1));
    let unwatched = episode("Unwatched", Some(1), Some(2));
    seed_play_count(&mut cache, &watched, u.owner, 4);
    seed_play_count(&mut cache, &unwatched, u.owner, 0);
    aggregate(&mut cache, &series, &[&watched, &unwatched]);
    assert_eq!(play_count_for_user(&series, u.owner, Some(&cache)), 0);
}

#[test]
fn play_count_series_aggregation_is_per_user() {
    let u = users();
    let mut cache = SortCache::default();
    let series = show("Shared Series");
    let child = episode("Shared Series S01E01", Some(1), Some(1));
    seed_play_count(&mut cache, &child, u.owner, 5);
    seed_play_count(&mut cache, &child, u.other, 1);
    aggregate(&mut cache, &series, &[&child]);
    assert_eq!(play_count_for_user(&series, u.owner, Some(&cache)), 5);
    assert_eq!(play_count_for_user(&series, u.other, Some(&cache)), 1);
}

#[test]
fn play_count_with_no_children_reads_the_containers_own_row() {
    let u = users();
    let mut cache = SortCache::default();
    let season = season_of("Empty Season");
    aggregate(&mut cache, &season, &[]);
    seed_play_count(&mut cache, &season, u.owner, 3);
    assert_eq!(play_count_for_user(&season, u.owner, Some(&cache)), 3);
}

#[test]
fn play_count_child_without_a_row_counts_zero_and_drags_the_minimum_down() {
    let u = users();
    let mut cache = SortCache::default();
    let watched = episode("Watched", Some(1), Some(1));
    let never_played = episode("NeverPlayed", Some(1), Some(2));
    seed_play_count(&mut cache, &watched, u.owner, 5);
    let season = season_of("Mixed Season");
    aggregate(&mut cache, &season, &[&watched, &never_played]);
    assert_eq!(play_count_for_user(&season, u.owner, Some(&cache)), 0);
}

#[test]
fn play_count_aggregate_children_are_per_user() {
    let u = users();
    let mut cache = SortCache::default();
    let first_child = episode("First", Some(1), Some(1));
    let second_child = episode("Second", Some(1), Some(2));
    seed_play_count(&mut cache, &first_child, u.owner, 4);
    seed_play_count(&mut cache, &second_child, u.owner, 4);
    seed_play_count(&mut cache, &first_child, u.other, 9);
    seed_play_count(&mut cache, &second_child, u.other, 9);
    let season = season_of("PerUser Season");
    aggregate(&mut cache, &season, &[&first_child, &second_child]);
    assert_eq!(play_count_for_user(&season, u.owner, Some(&cache)), 4);
    assert_eq!(play_count_for_user(&season, u.other, Some(&cache)), 9);
}

// ---- PlayCount: repeat sorts ----

#[test]
fn play_count_order_by_twice_gives_the_same_result() {
    let u = users();
    let mut cache = SortCache::default();
    let a = movie("A");
    let b = movie("B");
    seed_play_count(&mut cache, &a, u.owner, 3);
    seed_play_count(&mut cache, &b, u.owner, 1);
    let order = play_count_order(false);
    let items = [&a, &b];
    assert_eq!(
        by_order_by(&order, &items, u.owner, &cache),
        by_order_by(&order, &items, u.owner, &cache)
    );
}

#[test]
fn play_count_order_by_keeps_users_apart_in_one_cache() {
    let u = users();
    let mut cache = SortCache::default();
    let a = movie("A");
    let b = movie("B");
    seed_play_count(&mut cache, &a, u.owner, 9);
    seed_play_count(&mut cache, &a, u.other, 1);
    seed_play_count(&mut cache, &b, u.owner, 1);
    seed_play_count(&mut cache, &b, u.other, 9);
    let order = play_count_order(false);
    let items = [&a, &b];
    assert_eq!(by_order_by(&order, &items, u.owner, &cache), ["B", "A"]);
    assert_eq!(by_order_by(&order, &items, u.other, &cache), ["A", "B"]);
}

// ---- LastPlayedOrder / LastPlayedOrderDesc / LastPlayedOrderBase ----

#[rstest]
#[case(false, &["Old", "Mid", "Recent"])]
#[case(true, &["Recent", "Mid", "Old"])]
fn last_played_order_by_sorts_by_last_play(#[case] descending: bool, #[case] expected: &[&str]) {
    let u = users();
    let mut cache = SortCache::default();
    let recent = movie("Recent");
    let old = movie("Old");
    let mid = movie("Mid");
    seed_user_data(&mut cache, &recent, u.owner, Some(utc(2024, 6, 1)));
    seed_user_data(&mut cache, &old, u.owner, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &mid, u.owner, Some(utc(2022, 3, 1)));
    let sorted = by_order_by(
        &last_played_order(descending),
        &[&recent, &old, &mid],
        u.owner,
        &cache,
    );
    assert_eq!(sorted, expected);
}

#[rstest]
#[case(false)]
#[case(true)]
fn last_played_order_by_and_sort_key_agree(#[case] descending: bool) {
    let u = users();
    let mut cache = SortCache::default();
    let never = movie("Never");
    let old = movie("Old");
    let recent = movie("Recent");
    seed_user_data(&mut cache, &old, u.owner, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &recent, u.owner, Some(utc(2024, 1, 1)));
    let items = [&recent, &never, &old];
    let order = last_played_order(descending);
    assert_eq!(
        by_order_by(&order, &items, u.owner, &cache),
        by_key(&order, &items, u.owner, &cache, descending)
    );
}

#[rstest]
#[case(false)]
#[case(true)]
fn last_played_order_by_and_sort_key_agree_when_dates_tie(#[case] descending: bool) {
    let u = users();
    let mut cache = SortCache::default();
    let tie = utc(2023, 1, 1);
    let tied_first = movie("TiedA");
    let tied_second = movie("TiedB");
    let distinct = movie("Distinct");
    seed_user_data(&mut cache, &tied_first, u.owner, Some(tie));
    seed_user_data(&mut cache, &tied_second, u.owner, Some(tie));
    seed_user_data(&mut cache, &distinct, u.owner, Some(utc(2024, 1, 1)));
    let items = [&distinct, &tied_first, &tied_second];
    let order = last_played_order(descending);
    assert_eq!(
        by_order_by(&order, &items, u.owner, &cache),
        by_key(&order, &items, u.owner, &cache, descending)
    );
}

#[test]
fn last_played_descending_key_is_the_ascending_key() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("X");
    let date = utc(2023, 5, 1);
    seed_user_data(&mut cache, &item, u.owner, Some(date));
    let ctx = context(u.owner, &cache);
    assert_eq!(
        last_played_key(&last_played_order(false), &item, &ctx),
        date
    );
    assert_eq!(last_played_key(&last_played_order(true), &item, &ctx), date);
}

#[rstest]
#[case(false, &["NeverPlayed", "Early", "Late"])]
#[case(true, &["Late", "Early", "NeverPlayed"])]
fn last_played_unwatched_items_sort_first_ascending_and_last_descending(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let u = users();
    let mut cache = SortCache::default();
    let never = movie("NeverPlayed");
    let early = movie("Early");
    let late = movie("Late");
    seed_user_data(&mut cache, &early, u.owner, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &late, u.owner, Some(utc(2024, 1, 1)));
    let sorted = by_order_by(
        &last_played_order(descending),
        &[&late, &never, &early],
        u.owner,
        &cache,
    );
    assert_eq!(sorted, expected);
}

#[test]
fn last_played_key_of_one_item_differs_per_user() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Shared");
    seed_user_data(&mut cache, &item, u.owner, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &item, u.other, Some(utc(2024, 1, 1)));
    let order = last_played_order(false);
    assert_eq!(
        last_played_key(&order, &item, &context(u.owner, &cache)),
        utc(2020, 1, 1)
    );
    assert_eq!(
        last_played_key(&order, &item, &context(u.other, &cache)),
        utc(2024, 1, 1)
    );
}

#[test]
fn last_played_total_key_is_the_latest_of_the_configured_users() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Shared");
    let owner_date = utc(2021, 5, 1);
    let other_date = utc(2024, 2, 1);
    seed_user_data(&mut cache, &item, u.owner, Some(owner_date));
    seed_user_data(&mut cache, &item, u.other, Some(other_date));
    let mut total = order("LastPlayed (all users) Ascending");
    total.set_aggregate_users(&[u.owner, u.other]);
    assert_eq!(
        last_played_key(&total, &item, &context(u.owner, &cache)),
        other_date
    );
}

#[test]
fn last_played_total_key_without_configured_users_is_the_owners() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Fallback");
    let owner_date = utc(2022, 7, 1);
    seed_user_data(&mut cache, &item, u.owner, Some(owner_date));
    seed_user_data(&mut cache, &item, u.other, Some(utc(2025, 1, 1)));
    let total = order("LastPlayed (all users) Ascending");
    assert_eq!(
        last_played_key(&total, &item, &context(u.owner, &cache)),
        owner_date
    );
}

// ---- LastPlayed: missing-data states ----

#[test]
fn last_played_of_a_default_row_is_min_value() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("DefaultRow");
    seed_user_data(&mut cache, &item, u.owner, None);
    assert_eq!(
        last_played_key(&last_played_order(false), &item, &context(u.owner, &cache)),
        date_min()
    );
}

#[test]
fn last_played_without_a_row_is_min_value() {
    let u = users();
    let cache = SortCache::default();
    let item = movie("NoRow");
    assert_eq!(
        last_played_key(&last_played_order(false), &item, &context(u.owner, &cache)),
        date_min()
    );
}

#[test]
fn last_played_key_without_user_data_is_min_value() {
    let u = users();
    let item = movie("NullManager");
    let ctx = SortContext {
        user: Some(u.owner),
        data: None,
    };
    assert_eq!(
        last_played_key(&last_played_order(false), &item, &ctx),
        date_min()
    );
}

#[test]
fn last_played_order_by_without_user_data_leaves_the_items_unsorted() {
    let u = users();
    let b = movie("B");
    let a = movie("A");
    let ctx = SortContext {
        user: Some(u.owner),
        data: None,
    };
    assert_eq!(
        names(&last_played_order(false).order_by(&[&b, &a], &ctx)),
        ["B", "A"]
    );
}

#[test]
fn last_played_key_without_a_user_is_min_value() {
    let cache = SortCache::default();
    let item = movie("NullUser");
    let ctx = SortContext {
        user: None,
        data: Some(&cache),
    };
    assert_eq!(
        last_played_key(&last_played_order(false), &item, &ctx),
        date_min()
    );
}

// ---- LastPlayed: GetLastPlayedDateFromUserData ----

#[test]
fn last_played_date_of_no_user_data_is_min_value() {
    assert_eq!(last_played_date(None), date_min());
}

#[test]
fn last_played_date_of_a_row_is_its_stored_date() {
    let played = utc(2024, 3, 15);
    let row_data = SortUserData {
        play_count: 0,
        last_played_date: Some(played),
    };
    assert_eq!(last_played_date(Some(row_data)), played);
}

#[test]
fn last_played_date_of_a_row_without_one_is_min_value() {
    assert_eq!(last_played_date(Some(SortUserData::default())), date_min());
}

// ---- LastPlayed: GetAggregateLastPlayedDate ----

#[test]
fn aggregate_last_played_without_cached_children_is_none() {
    let u = users();
    let series = show("X");
    assert_eq!(
        aggregate_last_played_date(&series, u.owner, &SortCache::default()),
        None
    );
}

#[rstest]
#[case(BaseItemKind::Series)]
#[case(BaseItemKind::Season)]
#[case(BaseItemKind::MusicAlbum)]
fn aggregate_last_played_of_containers_is_the_latest_cached_child(#[case] kind: BaseItemKind) {
    let u = users();
    let mut cache = SortCache::default();
    let early_child = episode("Early", Some(1), Some(1));
    let late_child = episode("Late", Some(1), Some(2));
    seed_user_data(&mut cache, &early_child, u.owner, Some(utc(2020, 1, 1)));
    // Played false upstream: the last play still counts.
    seed_user_data(&mut cache, &late_child, u.owner, Some(utc(2024, 1, 1)));
    let container = row(kind, "Aggregate");
    aggregate(&mut cache, &container, &[&early_child, &late_child]);
    assert_eq!(
        aggregate_last_played_date(&container, u.owner, &cache),
        Some(utc(2024, 1, 1))
    );
}

#[test]
fn aggregate_last_played_never_aggregates_a_non_container() {
    let u = users();
    let mut cache = SortCache::default();
    let item = movie("Movie");
    let child = episode("Child", Some(1), Some(1));
    seed_user_data(&mut cache, &child, u.owner, Some(utc(2024, 1, 1)));
    aggregate(&mut cache, &item, &[&child]);
    assert_eq!(aggregate_last_played_date(&item, u.owner, &cache), None);
}

#[test]
fn aggregate_last_played_children_are_per_user() {
    let u = users();
    let mut cache = SortCache::default();
    let series = show("Series");
    let child = episode("Series S01E01", Some(1), Some(1));
    seed_user_data(&mut cache, &child, u.owner, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &child, u.other, Some(utc(2024, 1, 1)));
    aggregate(&mut cache, &series, &[&child]);
    assert_eq!(
        aggregate_last_played_date(&series, u.owner, &cache),
        Some(utc(2020, 1, 1))
    );
    assert_eq!(
        aggregate_last_played_date(&series, u.other, &cache),
        Some(utc(2024, 1, 1))
    );
}

#[test]
fn last_played_key_of_a_container_prefers_the_aggregate_to_its_own_row() {
    let u = users();
    let mut cache = SortCache::default();
    let series = show("Series");
    seed_user_data(&mut cache, &series, u.owner, Some(utc(2020, 1, 1)));
    let child = episode("Series S01E01", Some(1), Some(1));
    seed_user_data(&mut cache, &child, u.owner, Some(utc(2024, 1, 1)));
    aggregate(&mut cache, &series, &[&child]);
    assert_eq!(
        last_played_key(
            &last_played_order(false),
            &series,
            &context(u.owner, &cache)
        ),
        utc(2024, 1, 1)
    );
}

#[rstest]
#[case(false)]
#[case(true)]
fn last_played_key_of_a_container_without_children_reads_its_own_row(#[case] empty_entry: bool) {
    let u = users();
    let mut cache = SortCache::default();
    let series = show("Series");
    seed_user_data(&mut cache, &series, u.owner, Some(utc(2020, 1, 1)));
    if empty_entry {
        aggregate(&mut cache, &series, &[]);
    }
    assert_eq!(
        last_played_key(
            &last_played_order(false),
            &series,
            &context(u.owner, &cache)
        ),
        utc(2020, 1, 1)
    );
}

// ---- LastPlayed: repeat sorts ----

#[test]
fn last_played_order_by_twice_gives_the_same_result() {
    let u = users();
    let mut cache = SortCache::default();
    let a = movie("A");
    let b = movie("B");
    seed_user_data(&mut cache, &a, u.owner, Some(utc(2023, 1, 1)));
    seed_user_data(&mut cache, &b, u.owner, Some(utc(2021, 1, 1)));
    let order = last_played_order(false);
    let items = [&a, &b];
    assert_eq!(
        by_order_by(&order, &items, u.owner, &cache),
        by_order_by(&order, &items, u.owner, &cache)
    );
}

#[test]
fn last_played_order_by_keeps_users_apart_in_one_cache() {
    let u = users();
    let mut cache = SortCache::default();
    let a = movie("A");
    let b = movie("B");
    seed_user_data(&mut cache, &a, u.owner, Some(utc(2024, 1, 1)));
    seed_user_data(&mut cache, &a, u.other, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &b, u.owner, Some(utc(2020, 1, 1)));
    seed_user_data(&mut cache, &b, u.other, Some(utc(2024, 1, 1)));
    let order = last_played_order(false);
    let items = [&a, &b];
    assert_eq!(by_order_by(&order, &items, u.owner, &cache), ["B", "A"]);
    assert_eq!(by_order_by(&order, &items, u.other, &cache), ["A", "B"]);
}
