// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The order tests (`Core/Orders/*Tests`, `MultiSortPipelineTests`,
//! `NaturalStringComparerTests`), transliterated, and Ferrofin's own limits
//! tests. Upstream's tests build live `BaseItem`s and pass a
//! `RefreshCache` and an `IUserDataManager`; here they build rows and a
//! [`SortCache`], which holds what the refresh loads before it sorts. A
//! test whose point is a manager call the cache missed has no Rust form:
//! the sort never calls out; each file's header names the ones it leaves
//! out.

use std::cmp::Ordering;

use chrono::{DateTime, TimeZone as _, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use uuid::Uuid;

use super::*;

mod factory_tests;
mod limits;
mod multi_sort;
mod name;
mod natural_comparer;
mod numeric_and_date;
mod random_and_no_order;
mod resolution;
mod user_data;

/// A row of `kind` named `name`, with a fresh id.
pub(super) fn row(kind: BaseItemKind, name: &str) -> BaseItemEntity {
    BaseItemEntity {
        id: guid_to_db(Uuid::new_v4()),
        type_: kind.stored_type_name().expect("stored type").to_owned(),
        name: Some(name.to_owned()),
        ..BaseItemEntity::default()
    }
}

/// A movie row.
pub(super) fn movie(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Movie, name)
}

/// An episode row with its season (`ParentIndexNumber`) and number
/// (`IndexNumber`).
pub(super) fn episode(name: &str, season: Option<i64>, number: Option<i64>) -> BaseItemEntity {
    BaseItemEntity {
        parent_index_number: season,
        index_number: number,
        ..row(BaseItemKind::Episode, name)
    }
}

/// An audio row.
pub(super) fn audio(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Audio, name)
}

/// The row's id.
pub(super) fn id_of(row: &BaseItemEntity) -> Uuid {
    Uuid::parse_str(&row.id).expect("row id")
}

/// The rows as the borrowed list the orders take.
pub(super) fn refs(rows: &[BaseItemEntity]) -> Vec<&BaseItemEntity> {
    rows.iter().collect()
}

/// The rows' names, in order.
pub(super) fn names(rows: &[&BaseItemEntity]) -> Vec<String> {
    rows.iter()
        .map(|r| r.name.clone().unwrap_or_default())
        .collect()
}

/// A UTC midnight.
pub(super) fn utc(year: i32, month: u32, day: u32) -> DateTime<Utc> {
    utc_hms(year, month, day, 0, 0, 0)
}

/// A UTC time of day.
pub(super) fn utc_hms(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .expect("valid date")
}

/// The order a registered sort name builds.
pub(super) fn order(name: &str) -> Order {
    create_order(Some(name)).expect("a ported order")
}

/// A context with neither a user nor sort data.
pub(super) fn no_context() -> SortContext<'static> {
    SortContext::default()
}

/// A context for `user` over `data`.
pub(super) fn context(user: Uuid, data: &dyn SortData) -> SortContext<'_> {
    SortContext {
        user: Some(user),
        data: Some(data),
    }
}

/// The items sorted by the order's key alone, in the given direction, as
/// upstream's tests sort through `GetSortKey` (LINQ's stable `OrderBy` /
/// `OrderByDescending`).
pub(super) fn sort_by_key<'a>(
    order: &Order,
    items: &[&'a BaseItemEntity],
    context: &SortContext<'_>,
    descending: bool,
) -> Vec<&'a BaseItemEntity> {
    let keys: Vec<SortKey> = items
        .iter()
        .map(|row| order.sort_key(row, context, None))
        .collect();
    let mut indexed: Vec<usize> = (0..items.len()).collect();
    indexed.sort_by(|a, b| {
        let by_key = keys[*a].compare(&keys[*b]);
        if descending { by_key.reverse() } else { by_key }
    });
    indexed.into_iter().map(|i| items[i]).collect()
}

/// The order of two items' keys.
pub(super) fn compare_keys(
    order: &Order,
    a: &BaseItemEntity,
    b: &BaseItemEntity,
    context: &SortContext<'_>,
) -> Ordering {
    order
        .sort_key(a, context, None)
        .compare(&order.sort_key(b, context, None))
}

// ---- The key and helper primitives (Ferrofin's own) ----

#[test]
fn dotnet_float_order_puts_nan_first() {
    assert_eq!(
        dotnet_float_cmp(f64::NAN, f64::NEG_INFINITY),
        Ordering::Less
    );
    assert_eq!(dotnet_float_cmp(f64::NAN, f64::NAN), Ordering::Equal);
    assert_eq!(dotnet_float_cmp(1.0, f64::NAN), Ordering::Greater);
    assert_eq!(dotnet_float_cmp(1.0, 2.0), Ordering::Less);
}

#[test]
fn date_min_is_dotnets_min_value() {
    assert_eq!(date_min(), utc(1, 1, 1));
    assert_eq!(day_ticks(date_min()), 0);
    // DateTime(2024, 3, 1).Ticks
    assert_eq!(
        day_ticks(utc_hms(2024, 3, 1, 13, 5, 0)),
        638_448_480_000_000_000
    );
}

#[test]
fn guid_hash_is_dotnets() {
    // Guid.GetHashCode XORs the struct's four int words: _a, _b | _c << 16,
    // and the eight trailing bytes as two little-endian words.
    let id = Uuid::parse_str("00000001-0002-0003-0405-060708090a0b").expect("guid");
    assert_eq!(
        dotnet_guid_hash(id),
        1 ^ 0x0003_0002 ^ 0x0706_0504 ^ 0x0b0a_0908
    );
    assert_eq!(dotnet_guid_hash(Uuid::nil()), 0);
}

#[test]
fn simplified_keys_drop_the_tie_breakers() {
    let date = SortKey::Date(utc_hms(2024, 5, 6, 7, 8, 9)).simplified();
    assert_eq!(date, SortKey::Date(utc(2024, 5, 6)));
    let tuple = SortKey::tuple(
        SortKey::Int(3),
        SortKey::Int(1),
        SortKey::Int(2),
        SortKey::Int(4),
    )
    .simplified();
    assert_eq!(tuple, SortKey::Int(3));
    assert_eq!(SortKey::Int(7).simplified(), SortKey::Int(7));
}

#[test]
fn the_sort_cache_answers_what_it_holds() {
    let item = Uuid::new_v4();
    let user = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache.series_names.insert(item, "Show".to_owned());
    cache.user_data.insert(
        (item, user),
        SortUserData {
            play_count: 2,
            last_played_date: None,
        },
    );
    assert_eq!(cache.series_name(item), Some("Show"));
    assert_eq!(cache.series_sort_name(item), None);
    assert_eq!(cache.user_data(item, user).map(|d| d.play_count), Some(2));
    assert_eq!(cache.user_data(item, Uuid::new_v4()), None);
    assert!(cache.aggregation_children(item).is_none());
    assert!(cache.container_children(item).is_none());
    assert!(cache.media_streams(item).is_none());
    assert_eq!(cache.last_episode_air_date(item), None);
}
