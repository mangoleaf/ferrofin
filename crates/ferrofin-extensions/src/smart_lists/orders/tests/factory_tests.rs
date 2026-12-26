// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/Orders/OrderFactoryTests.cs`, transliterated. The round-robin,
//! similarity, rule-block and external-list orders are not ported yet, so
//! the sweeps over every registered name expect
//! [`OrderError::NotYetPorted`] for those and the ported behaviour for the
//! rest.
//!
//! Left out, having no Rust form:
//! - `OrderMap_ProducesEveryConcreteOrderSubclass_ExceptThePipelineOnlyWrapper`
//!   (a reflection sweep over the assembly's `Order` subclasses);
//! - `EverySortOptionOfferedByTheConfigUi_ResolvesToARegisteredOrder`,
//!   `ConfigUiOrderlessSorts_MatchOrderFactoryDirectionlessOrders` and the
//!   UI half of `CreateOrder_ResolutionSortOfferedByTheUi_ShouldResolveToAResolutionOrder`
//!   (they read the embedded `config-core.js`, which the configuration-page
//!   step brings; the factory half is kept);
//! - `CreateOrder_SimilarityDescending_PutsTheHighestScoreFirstDespiteTheInvertedClassNames`
//!   (the similarity order is not ported yet);
//! - `Order_OrderBy_NullItems_ReturnsEmptyRatherThanThrowing` (a row list
//!   holds no nulls) and
//!   `Order_OrderByWithUserContext_DelegatesToTheSingleArgumentOverload`
//!   (a subclass overriding one overload; the orders are an enum).
//!   `Order_OrderBy_DefaultImplementationIsAPassthrough` and
//!   `Order_GetSortKey_DefaultImplementationFallsBackToItemName` run against
//!   `NoOrder`, the order that keeps every default.

use rstest::rstest;

use super::*;

/// The sort names the plugin promises to serve, hardcoded on purpose.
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

/// The registered names whose orders are not ported yet.
const NOT_PORTED: &[&str] = &[
    "Similarity Ascending",
    "Similarity Descending",
    "Rule Block Order Ascending",
    "Rule Block Order Descending",
    "External List Order Ascending",
    "External List Order Descending",
    "Round Robin Ascending",
    "Round Robin Descending",
    "Random Round Robin",
    "Shuffled Round Robin",
    "Least Recently Watched Round Robin",
];

fn is_ported(name: &str) -> bool {
    !NOT_PORTED.contains(&name)
}

fn registered() -> Vec<String> {
    registered_sort_names()
}

// ---- The registry's shape ----

#[test]
fn the_registry_holds_exactly_the_documented_sort_names() {
    let actual = registered();
    let mut deduplicated = REGISTERED_SORT_NAMES.to_vec();
    deduplicated.sort_unstable();
    deduplicated.dedup();
    assert_eq!(deduplicated.len(), REGISTERED_SORT_NAMES.len());
    let missing: Vec<&&str> = REGISTERED_SORT_NAMES
        .iter()
        .filter(|name| !actual.iter().any(|a| a == **name))
        .collect();
    let extra: Vec<&String> = actual
        .iter()
        .filter(|a| !REGISTERED_SORT_NAMES.contains(&a.as_str()))
        .collect();
    assert!(missing.is_empty(), "not registered: {missing:?}");
    assert!(extra.is_empty(), "registered but undocumented: {extra:?}");
    assert_eq!(actual.len(), REGISTERED_SORT_NAMES.len());
}

#[test]
fn a_registered_sort_name_builds_an_order_reporting_that_exact_name() {
    for name in REGISTERED_SORT_NAMES {
        let created = create_order(Some(*name));
        if is_ported(name) {
            let order = created.expect("a ported order");
            assert_eq!(order.name(), *name);
            if *name != "NoOrder" {
                assert_ne!(
                    order.kind,
                    OrderKind::NoOrder,
                    "{name} fell back to NoOrder"
                );
            }
        } else {
            assert_eq!(created, Err(OrderError::NotYetPorted((*name).to_owned())));
        }
    }
}

#[test]
fn creating_an_order_twice_gives_independent_values() {
    for name in REGISTERED_SORT_NAMES.iter().filter(|n| is_ported(n)) {
        let mut first = order(name);
        let second = order(name);
        assert_eq!(first, second);
        first.set_aggregate_users(&[Uuid::new_v4()]);
        if first.is_aggregate_users_order() {
            assert_ne!(first, second, "{name}: state leaked between two orders");
        }
    }
}

#[rstest]
#[case(Some(""))]
#[case(None)]
#[case(Some("Totally Bogus Sort"))]
#[case(Some("ProductionYear"))] // a bare directional name: a direction must be appended
#[case(Some("productionyear ascending"))] // the lookup is ordinal
#[case(Some("ProductionYear  Ascending"))] // a double space
#[case(Some("ProductionYear Asc"))]
fn an_unrecognised_name_falls_back_to_no_order(#[case] sort_name: Option<&str>) {
    let order = create_order(sort_name).expect("an order");
    assert_eq!(order.kind, OrderKind::NoOrder);
    assert_eq!(order.name(), "NoOrder");
}

#[test]
fn every_directional_sort_registers_both_directions_as_distinct_orders() {
    let names = registered();
    let ascending: Vec<&String> = names.iter().filter(|n| n.ends_with(" Ascending")).collect();
    let descending: Vec<&String> = names
        .iter()
        .filter(|n| n.ends_with(" Descending"))
        .collect();
    assert_ne!(ascending.len(), 0);
    assert_eq!(ascending.len(), descending.len());
    for ascending_name in &ascending {
        let base = ascending_name
            .strip_suffix(" Ascending")
            .expect("the suffix");
        let descending_name = format!("{base} Descending");
        assert!(
            names.contains(&descending_name),
            "'{ascending_name}' is registered but '{descending_name}' is not"
        );
        if is_ported(ascending_name) {
            assert_ne!(order(ascending_name), order(&descending_name));
        }
    }
    for descending_name in &descending {
        let base = descending_name
            .strip_suffix(" Descending")
            .expect("the suffix");
        assert!(
            names.contains(&format!("{base} Ascending")),
            "'{descending_name}' is registered but '{base} Ascending' is not"
        );
    }
}

#[test]
fn is_descending_matches_the_descending_suffix_for_every_ported_name() {
    for name in REGISTERED_SORT_NAMES.iter().filter(|n| is_ported(n)) {
        // Round Robin Descending is upstream's one exception; it is not
        // ported yet.
        let expected = name.ends_with(" Descending") && *name != "Round Robin Descending";
        assert_eq!(order(name).is_descending(), expected, "{name}");
    }
}

#[test]
fn is_directionless_is_true_exactly_for_names_registered_without_a_direction() {
    let names = registered();
    for name in REGISTERED_SORT_NAMES {
        let has_direction = name.ends_with(" Ascending") || name.ends_with(" Descending");
        assert_eq!(is_directionless(Some(*name)), !has_direction, "{name}");
        if !has_direction {
            assert!(!names.contains(&format!("{name} Ascending")));
            assert!(!names.contains(&format!("{name} Descending")));
        }
    }
}

#[rstest]
#[case(Some(""))]
#[case(None)]
#[case(Some("Random Round Robin "))]
#[case(Some("random"))]
fn is_directionless_is_false_for_an_unrecognised_name(#[case] sort_name: Option<&str>) {
    assert!(!is_directionless(sort_name));
}

// ---- The factory wires up working, correctly directed sorts ----

#[test]
fn production_year_ascending_and_descending_give_opposite_orders() {
    let with_year = |name: &str, year: i64| BaseItemEntity {
        production_year: Some(year),
        ..movie(name)
    };
    let items = vec![
        with_year("Mid", 1999),
        with_year("New", 2010),
        with_year("Old", 1980),
    ];
    let ascending = order("ProductionYear Ascending").order_by(&refs(&items), &no_context());
    let descending = order("ProductionYear Descending").order_by(&refs(&items), &no_context());
    assert_eq!(names(&ascending), ["Old", "Mid", "New"]);
    assert_eq!(names(&descending), ["New", "Mid", "Old"]);
}

#[test]
fn the_resolution_sort_resolves_to_a_resolution_order() {
    let ascending = order("Resolution Ascending");
    let descending = order("Resolution Descending");
    assert_eq!(ascending.kind, OrderKind::Resolution);
    assert_eq!(descending.kind, OrderKind::Resolution);
    assert_eq!(ascending.name(), "Resolution Ascending");
    assert_eq!(descending.name(), "Resolution Descending");
    assert!(descending.is_descending());
}

// ---- The defaults NoOrder keeps ----

#[test]
fn no_order_is_a_passthrough() {
    let items = vec![movie("C"), movie("A"), movie("B")];
    let sorted = order("NoOrder").order_by(&refs(&items), &no_context());
    assert_eq!(names(&sorted), ["C", "A", "B"]);
}

#[test]
fn no_order_key_falls_back_to_the_item_name() {
    let no_order = order("NoOrder");
    assert_eq!(
        no_order.sort_key(&movie("The Matrix"), &no_context(), None),
        SortKey::Text("The Matrix".to_owned())
    );
    let unnamed = BaseItemEntity {
        name: None,
        ..movie("")
    };
    assert_eq!(
        no_order.sort_key(&unnamed, &no_context(), None),
        SortKey::Text(String::new())
    );
}

#[test]
fn no_order_preserves_the_input_order_exactly() {
    let items = vec![movie("Zebra"), movie("Apple"), movie("Mango")];
    let no_order = order("NoOrder");
    let ids = |rows: &[&BaseItemEntity]| rows.iter().map(|r| id_of(r)).collect::<Vec<_>>();
    let expected: Vec<Uuid> = items.iter().map(id_of).collect();
    assert_eq!(
        ids(&no_order.order_by(&refs(&items), &no_context())),
        expected
    );
    let cache = SortCache::default();
    assert_eq!(
        ids(&no_order.order_by(&refs(&items), &context(Uuid::new_v4(), &cache))),
        expected
    );
    assert!(!no_order.is_descending());
}
