// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/Orders/RandomAndNoOrderTests.cs`, transliterated.
//!
//! Upstream's `PropertyOrder<T>` probe subclasses have no Rust form, since
//! the orders are an enum. Their tests run against the orders they mirror:
//! `YearProbeOrder` becomes `ProductionYear` and `NaturalAlbumProbeOrder`
//! becomes `AlbumName`. `PlainAlbumProbeOrder`, which keeps the default
//! comparer, becomes a `SortKey::Text` comparison. `ComparableTuple4`
//! becomes `SortKey::Tuple`, with `PrimaryValue` as `SortKey::simplified`.
//!
//! Left out:
//! - `NoOrder_OrderBy_NullItems_ReturnsEmptyInsteadOfThrowing` and
//!   `PropertyOrder_OrderBy_NullItems_ReturnsEmptyOnBothOverloads`: an item
//!   list is never null. The empty-list half of
//!   `RandomOrder_OrderBy_EmptyOrNullOrSingle_IsHandledWithoutThrowing` is
//!   kept.
//! - `PropertyOrder_OrderBy_SimpleOverload_CallsGetSortValueWithAllContextNull`
//!   and `PropertyOrder_OrderBy_UserOverload_ForwardsUserAndRefreshCacheToGetSortValue`:
//!   they record a probe subclass's calls. The single key function takes
//!   the context directly.
//! - `PropertyOrder_GetSortKey_CarriesAnOverriddenComparer_ButLeavesDefaultComparerValuesBare`
//!   keeps only its natural half. The `ComparerBackedKey` wrapper is a
//!   `SortKey` variant here.
//! - `ComparableTuple4_CompareTo_Null_ReturnsOne`,
//!   `ComparableTuple4_CompareTo_WrongType_ThrowsArgumentException` and
//!   `ComparableTuple4_CompareTo_NullSlotValue_SortsBeforeANonNullOne`: a key
//!   is never null, and keys of different shapes compare by variant rather
//!   than throwing.

use std::collections::{HashMap, HashSet};

use rstest::rstest;

use super::*;

fn item_with_album(name: &str, album: &str) -> BaseItemEntity {
    BaseItemEntity {
        album: Some(album.to_owned()),
        ..movie(name)
    }
}

fn item_with_year(name: &str, year: i64) -> BaseItemEntity {
    BaseItemEntity {
        production_year: Some(year),
        ..movie(name)
    }
}

fn numbered_items() -> Vec<BaseItemEntity> {
    (0..25).map(|i| movie(&format!("Item {i:02}"))).collect()
}

fn sorted_names(rows: &[&BaseItemEntity]) -> Vec<String> {
    let mut all = names(rows);
    all.sort();
    all
}

fn int_tuple(a: i64, b: i64, c: i64, d: i64) -> SortKey {
    SortKey::tuple(
        SortKey::Int(a),
        SortKey::Int(b),
        SortKey::Int(c),
        SortKey::Int(d),
    )
}

fn song_tuple(third: SortKey) -> SortKey {
    SortKey::tuple(
        SortKey::Int(1),
        SortKey::Int(1),
        third,
        SortKey::Text(String::new()),
    )
}

// ---- NoOrder ----

#[test]
fn name_for_no_order_is_no_order() {
    assert_eq!(order("NoOrder").name(), "NoOrder");
}

#[test]
fn no_order_order_by_preserves_input_order_exactly() {
    let items = [movie("Zebra"), movie("Alpha"), movie("Middle")];
    let input = refs(&items);
    let result = order("NoOrder").order_by(&input, &no_context());
    assert_eq!(names(&result), ["Zebra", "Alpha", "Middle"]);
    for (kept, original) in result.iter().zip(&items) {
        assert!(std::ptr::eq(*kept, original));
    }
}

#[test]
fn no_order_order_by_with_user_overload_preserves_input_order_exactly() {
    let items = [movie("Zebra"), movie("Alpha"), movie("Middle")];
    let cache = SortCache::default();
    let result = order("NoOrder").order_by(&refs(&items), &context(Uuid::new_v4(), &cache));
    assert_eq!(names(&result), ["Zebra", "Alpha", "Middle"]);
}

#[rstest]
#[case(Some("The Matrix"), "The Matrix")]
#[case(Some(""), "")]
#[case(None, "")]
fn no_order_get_sort_key_falls_back_to_item_name(
    #[case] name: Option<&str>,
    #[case] expected: &str,
) {
    let item = BaseItemEntity {
        name: name.map(str::to_owned),
        sort_name: Some("sort name is ignored".to_owned()),
        ..movie("")
    };
    let cache = SortCache::default();
    let key = order("NoOrder").sort_key(&item, &context(Uuid::new_v4(), &cache), None);
    assert_eq!(key, SortKey::Text(expected.to_owned()));
}

// ---- RandomOrder.GetSortKey ----

#[test]
fn name_for_random_order_is_random() {
    assert_eq!(order("Random").name(), "Random");
}

#[test]
fn random_order_get_sort_key_returns_the_pre_generated_key_for_that_item_id() {
    let random = order("Random");
    let (a, b) = (movie("A"), movie("B"));
    let keys = HashMap::from([(id_of(&a), 30), (id_of(&b), 10)]);
    assert_eq!(
        random.sort_key(&a, &no_context(), Some(&keys)),
        SortKey::Int(30)
    );
    assert_eq!(
        random.sort_key(&b, &no_context(), Some(&keys)),
        SortKey::Int(10)
    );
}

#[test]
fn random_order_get_sort_key_keys_by_id_not_by_instance() {
    let random = order("Random");
    let first = movie("First");
    let second = BaseItemEntity {
        id: first.id.clone(),
        ..movie("Second")
    };
    let keys = HashMap::from([(id_of(&first), 77)]);
    assert_eq!(
        random.sort_key(&first, &no_context(), Some(&keys)),
        SortKey::Int(77)
    );
    assert_eq!(
        random.sort_key(&second, &no_context(), Some(&keys)),
        SortKey::Int(77)
    );
}

#[test]
fn random_order_get_sort_key_without_a_pre_generated_key_falls_back_to_id_hash_code() {
    let random = order("Random");
    let (mapped, unmapped) = (movie("Mapped"), movie("Unmapped"));
    let keys = HashMap::from([(id_of(&mapped), 111)]);
    let hash = SortKey::Int(i64::from(dotnet_guid_hash(id_of(&unmapped))));
    assert_eq!(random.sort_key(&unmapped, &no_context(), Some(&keys)), hash);
    assert_eq!(random.sort_key(&unmapped, &no_context(), None), hash);
    assert_eq!(
        random.sort_key(&mapped, &no_context(), Some(&keys)),
        SortKey::Int(111)
    );
}

fn sort_by_random_key(items: &[BaseItemEntity], keys: &HashMap<Uuid, i32>) -> Vec<String> {
    let random = order("Random");
    let mut sorted = refs(items);
    sorted.sort_by(|x, y| {
        random
            .sort_key(x, &no_context(), Some(keys))
            .compare(&random.sort_key(y, &no_context(), Some(keys)))
    });
    names(&sorted)
}

#[test]
fn random_order_sorting_by_get_sort_key_is_deterministic_for_a_given_key_set() {
    let items = [movie("A"), movie("B"), movie("C")];
    let keys = HashMap::from([
        (id_of(&items[0]), 30),
        (id_of(&items[1]), 10),
        (id_of(&items[2]), 20),
    ]);
    let first = sort_by_random_key(&items, &keys);
    let second = sort_by_random_key(&items, &keys);
    assert_eq!(first, ["B", "C", "A"]);
    assert_eq!(first, second);
}

#[test]
fn random_order_sorting_by_get_sort_key_with_different_keys_produces_a_different_arrangement() {
    let items = [movie("A"), movie("B"), movie("C")];
    let ids: Vec<Uuid> = items.iter().map(id_of).collect();
    let arranged_one = sort_by_random_key(
        &items,
        &HashMap::from([(ids[0], 30), (ids[1], 10), (ids[2], 20)]),
    );
    let arranged_two = sort_by_random_key(
        &items,
        &HashMap::from([(ids[0], 1), (ids[1], 3), (ids[2], 2)]),
    );
    assert_eq!(arranged_one, ["B", "C", "A"]);
    assert_eq!(arranged_two, ["A", "C", "B"]);
}

// ---- RandomOrder.OrderBy ----

#[test]
fn random_order_order_by_returns_every_input_item_exactly_once() {
    let items = numbered_items();
    let input = refs(&items);
    let result = order("Random").order_by(&input, &no_context());
    assert_eq!(result.len(), items.len());
    assert_eq!(sorted_names(&result), sorted_names(&input));
    let originals: HashSet<*const BaseItemEntity> = items.iter().map(std::ptr::from_ref).collect();
    assert!(
        result
            .iter()
            .all(|r| originals.contains(&std::ptr::from_ref(*r)))
    );
}

#[test]
fn random_order_order_by_actually_shuffles_rather_than_returning_input_order() {
    let items = numbered_items();
    let input = refs(&items);
    let input_names = names(&input);
    let random = order("Random");
    let mut saw_reordering = false;
    for _ in 0..5 {
        let result_names = names(&random.order_by(&input, &no_context()));
        assert_eq!(result_names.len(), input_names.len());
        if result_names != input_names {
            saw_reordering = true;
            break;
        }
    }
    assert!(
        saw_reordering,
        "the random order returned the input order on every attempt"
    );
}

#[test]
fn random_order_order_by_with_user_overload_still_shuffles_the_same_items() {
    let items = numbered_items();
    let input = refs(&items);
    let cache = SortCache::default();
    let result = order("Random").order_by(&input, &context(Uuid::new_v4(), &cache));
    assert_eq!(sorted_names(&result), sorted_names(&input));
}

#[test]
fn random_order_order_by_empty_or_single_is_handled_without_throwing() {
    let random = order("Random");
    assert_eq!(
        names(&random.order_by(&[], &no_context())),
        Vec::<String>::new()
    );
    let single = [movie("Only")];
    assert_eq!(
        names(&random.order_by(&refs(&single), &no_context())),
        ["Only"]
    );
}

// ---- PropertyOrder, through the orders the probes mirror ----

#[test]
fn property_order_order_by_sorts_by_get_sort_value_and_is_descending_reverses_it() {
    let items = [
        item_with_year("Mid", 2000),
        item_with_year("Old", 1980),
        item_with_year("New", 2020),
    ];
    let input = refs(&items);
    assert_eq!(
        names(&order("ProductionYear Ascending").order_by(&input, &no_context())),
        ["Old", "Mid", "New"]
    );
    assert_eq!(
        names(&order("ProductionYear Descending").order_by(&input, &no_context())),
        ["New", "Mid", "Old"]
    );
}

#[test]
fn property_order_get_sort_key_returns_the_same_value_the_sort_uses_and_forwards_the_cache() {
    let item = item_with_year("A", 1999);
    let cache = SortCache::default();
    let key =
        order("ProductionYear Ascending").sort_key(&item, &context(Uuid::new_v4(), &cache), None);
    assert_eq!(key, SortKey::Int(1999));
}

#[test]
fn property_order_get_sort_key_is_identical_for_ascending_and_descending() {
    let item = item_with_year("A", 1999);
    let cache = SortCache::default();
    let ctx = context(Uuid::new_v4(), &cache);
    let ascending = order("ProductionYear Ascending").sort_key(&item, &ctx, None);
    let descending = order("ProductionYear Descending").sort_key(&item, &ctx, None);
    assert_eq!(ascending, descending);
    assert_eq!(descending, SortKey::Int(1999));
}

#[test]
fn property_order_order_by_honours_an_overridden_comparer() {
    let items = [
        item_with_album("Ten", "10 Albums"),
        item_with_album("Two", "2 Albums"),
    ];
    assert_eq!(
        names(&order("AlbumName Ascending").order_by(&refs(&items), &no_context())),
        ["Two", "Ten"]
    );
    // The default comparer (the invariant culture) orders them as text.
    assert_eq!(
        SortKey::Text("10 Albums".to_owned()).compare(&SortKey::Text("2 Albums".to_owned())),
        Ordering::Less
    );
}

#[test]
fn property_order_get_sort_key_carries_an_overridden_comparer() {
    let item = item_with_album("Two", "2 Albums");
    let key = order("AlbumName Ascending").sort_key(&item, &no_context(), None);
    assert_eq!(key, SortKey::Natural("2 Albums".to_owned()));
}

#[test]
fn property_order_get_sort_key_ordering_matches_order_by_ordering_for_a_natural_comparer_order() {
    let items = [
        item_with_album("Ten", "10 Albums"),
        item_with_album("Two", "2 Albums"),
    ];
    let input = refs(&items);
    let album = order("AlbumName Ascending");
    let cache = SortCache::default();
    let ctx = context(Uuid::new_v4(), &cache);
    let single_sort = names(&album.order_by(&input, &ctx));
    let multi_sort = names(&sort_by_key(&album, &input, &ctx, false));
    assert_eq!(single_sort, ["Two", "Ten"]);
    assert_eq!(single_sort, multi_sort);
}

// ---- ComparableTuple4 ----

#[rstest]
#[case([1, 9, 9, 9], [2, 0, 0, 0], Ordering::Less)]
#[case([2, 0, 0, 0], [1, 9, 9, 9], Ordering::Greater)]
#[case([1, 1, 9, 9], [1, 2, 0, 0], Ordering::Less)]
#[case([1, 1, 1, 9], [1, 1, 2, 0], Ordering::Less)]
#[case([1, 1, 1, 1], [1, 1, 1, 2], Ordering::Less)]
#[case([1, 2, 3, 4], [1, 2, 3, 4], Ordering::Equal)]
fn comparable_tuple4_compare_to_compares_levels_in_order_short_circuiting_at_the_first_difference(
    #[case] left: [i64; 4],
    #[case] right: [i64; 4],
    #[case] expected: Ordering,
) {
    let a = int_tuple(left[0], left[1], left[2], left[3]);
    let b = int_tuple(right[0], right[1], right[2], right[3]);
    assert_eq!(a.compare(&b), expected);
}

#[test]
fn comparable_tuple4_sorting_produces_full_multi_level_ordering() {
    let tuples = [
        int_tuple(2, 1, 0, 0),
        int_tuple(1, 2, 0, 0),
        int_tuple(1, 1, 5, 0),
        int_tuple(1, 1, 0, 9),
        int_tuple(1, 1, 0, 1),
    ];
    let mut indexed: Vec<usize> = (0..tuples.len()).collect();
    indexed.sort_by(|a, b| tuples[*a].compare(&tuples[*b]));
    let primaries: Vec<SortKey> = indexed
        .iter()
        .map(|i| tuples[*i].clone().simplified())
        .collect();
    assert_eq!(primaries, [1, 1, 1, 1, 2].map(SortKey::Int).to_vec());
    assert_eq!(indexed, [4, 3, 2, 1, 0]);
}

#[test]
fn comparable_tuple4_compare_to_uses_the_per_slot_comparer_it_was_given() {
    let natural_2 = song_tuple(SortKey::Natural("2 - Song".to_owned()));
    let natural_10 = song_tuple(SortKey::Natural("10 - Song".to_owned()));
    assert_eq!(natural_2.compare(&natural_10), Ordering::Less);
    let plain_2 = song_tuple(SortKey::Text("2 - Song".to_owned()));
    let plain_10 = song_tuple(SortKey::Text("10 - Song".to_owned()));
    assert_eq!(plain_2.compare(&plain_10), Ordering::Greater);
}

#[test]
fn comparable_tuple4_compare_to_natural_comparer_handles_embedded_numbers_not_just_leading_ones() {
    let natural_2 = song_tuple(SortKey::Natural("Track 2".to_owned()));
    let natural_10 = song_tuple(SortKey::Natural("Track 10".to_owned()));
    assert_eq!(natural_2.compare(&natural_10), Ordering::Less);
    let plain_2 = song_tuple(SortKey::Text("Track 2".to_owned()));
    let plain_10 = song_tuple(SortKey::Text("Track 10".to_owned()));
    assert_eq!(plain_2.compare(&plain_10), Ordering::Greater);
}

#[test]
fn comparable_tuple4_primary_value_returns_item1_discarding_the_embedded_tiebreakers() {
    let first = SortKey::tuple(
        SortKey::Int(1999),
        SortKey::Int(3),
        SortKey::Natural("Zeta".to_owned()),
        SortKey::Text(String::new()),
    );
    let second = SortKey::tuple(
        SortKey::Int(1999),
        SortKey::Int(7),
        SortKey::Natural("Alpha".to_owned()),
        SortKey::Text(String::new()),
    );
    assert_ne!(first.compare(&second), Ordering::Equal);
    let (first_primary, second_primary) = (first.simplified(), second.simplified());
    assert_eq!(first_primary, SortKey::Int(1999));
    assert_eq!(first_primary.compare(&second_primary), Ordering::Equal);
}
