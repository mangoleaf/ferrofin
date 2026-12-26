// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Ferrofin's own tests of [`apply_limits`] (`SmartList.ApplyLimits`);
//! upstream ships none.

use rstest::rstest;

use super::*;

/// Ticks in a minute (`TimeSpan.TicksPerMinute`).
const TICKS_PER_MINUTE: i64 = 600_000_000;

/// A movie of `minutes` minutes, none for `None`.
fn of_minutes(name: &str, minutes: Option<f64>) -> BaseItemEntity {
    #[allow(clippy::cast_possible_truncation)] // whole tick counts in the tests
    let ticks = minutes.map(|m| (m * 600_000_000.0) as i64);
    BaseItemEntity {
        run_time_ticks: ticks,
        ..movie(name)
    }
}

fn five_movies() -> Vec<BaseItemEntity> {
    ["A", "B", "C", "D", "E"]
        .into_iter()
        .map(|n| of_minutes(n, Some(30.0)))
        .collect()
}

#[rstest]
#[case(0, 5)]
#[case(-1, 5)]
#[case(1, 1)]
#[case(3, 3)]
#[case(5, 5)]
#[case(9, 5)]
fn the_item_count_cuts_the_ordered_list(#[case] max_items: i32, #[case] expected: usize) {
    let rows = five_movies();
    let limited = apply_limits(&refs(&rows), max_items, 0);
    assert_eq!(limited.len(), expected);
    let all = names(&refs(&rows));
    assert_eq!(
        names(&limited),
        all[..expected].to_vec(),
        "keeps the head, in order"
    );
}

#[rstest]
#[case(0, 5)] // no limit
#[case(29, 0)] // the first item already passes it
#[case(30, 1)] // exactly reaching the limit is allowed
#[case(89, 2)]
#[case(90, 3)]
#[case(1000, 5)]
fn the_runtime_cuts_the_ordered_list(#[case] max_minutes: i32, #[case] expected: usize) {
    let rows = five_movies();
    assert_eq!(apply_limits(&refs(&rows), 0, max_minutes).len(), expected);
}

#[test]
fn an_item_that_would_pass_the_runtime_ends_the_list() {
    // A shorter item after the one that does not fit is not taken: the list
    // stops, it does not skip.
    let rows = vec![
        of_minutes("Long", Some(50.0)),
        of_minutes("Too long", Some(20.0)),
        of_minutes("Short", Some(5.0)),
    ];
    let limited = apply_limits(&refs(&rows), 0, 60);
    assert_eq!(names(&limited), ["Long"]);
}

#[test]
fn an_item_without_a_runtime_counts_no_minutes() {
    let rows = vec![
        of_minutes("A", Some(40.0)),
        of_minutes("Unknown", None),
        of_minutes("B", Some(20.0)),
        of_minutes("C", Some(1.0)),
    ];
    let limited = apply_limits(&refs(&rows), 0, 60);
    assert_eq!(names(&limited), ["A", "Unknown", "B"]);
}

#[test]
fn fractional_minutes_add_up_exactly() {
    // TimeSpan.TotalMinutes is a double: 3 × 20.5 = 61.5 passes 61.
    let rows: Vec<BaseItemEntity> = ["A", "B", "C"]
        .into_iter()
        .map(|n| BaseItemEntity {
            run_time_ticks: Some(20 * TICKS_PER_MINUTE + TICKS_PER_MINUTE / 2),
            ..movie(n)
        })
        .collect();
    assert_eq!(apply_limits(&refs(&rows), 0, 61).len(), 2);
    assert_eq!(apply_limits(&refs(&rows), 0, 62).len(), 3);
}

#[test]
fn both_limits_apply_and_the_first_reached_wins() {
    let rows = five_movies();
    assert_eq!(apply_limits(&refs(&rows), 2, 1000).len(), 2, "count first");
    assert_eq!(apply_limits(&refs(&rows), 4, 60).len(), 2, "runtime first");
}

#[test]
fn the_runtime_is_not_read_without_a_runtime_limit() {
    // Even an overlong runtime only matters to the time limit.
    let rows = vec![
        BaseItemEntity {
            run_time_ticks: Some(i64::MAX),
            ..movie("Huge")
        },
        movie("Next"),
    ];
    assert_eq!(apply_limits(&refs(&rows), 0, 0).len(), 2);
    assert_eq!(
        names(&apply_limits(&refs(&rows), 0, 10)),
        Vec::<String>::new()
    );
}

#[test]
fn an_empty_list_stays_empty() {
    assert_eq!(names(&apply_limits(&[], 5, 60)), Vec::<String>::new());
}
