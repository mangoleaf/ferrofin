// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/Orders/NumericAndDateOrderTests.cs`, transliterated. Left out,
//! having no Rust form (a row list holds no nulls):
//! `ReleaseDateOrder_OrderBy_NullItems_ReturnsEmpty`,
//! `TrackNumberOrder_OrderBy_NullItems_ReturnsEmpty` and
//! `ScalarOrders_GetSortKey_NullItem_ThrowsArgumentNullException`.

use rstest::rstest;

use super::*;

const TICKS_PER_MINUTE: i64 = 600_000_000;

/// A movie row with the numeric and date fields the orders read.
fn new_movie(
    name: &str,
    year: Option<i64>,
    rating: Option<f64>,
    runtime_ticks: Option<i64>,
    date_created: Option<DateTime<Utc>>,
    premiere: Option<DateTime<Utc>>,
) -> BaseItemEntity {
    BaseItemEntity {
        production_year: year,
        community_rating: rating,
        run_time_ticks: runtime_ticks,
        date_created,
        premiere_date: premiere,
        ..movie(name)
    }
}

fn movie_year(name: &str, year: Option<i64>) -> BaseItemEntity {
    new_movie(name, year, None, None, None, None)
}

fn movie_premiere(name: &str, premiere: Option<DateTime<Utc>>) -> BaseItemEntity {
    new_movie(name, None, None, None, None, premiere)
}

fn new_episode(
    name: &str,
    season: Option<i64>,
    number: Option<i64>,
    premiere: Option<DateTime<Utc>>,
) -> BaseItemEntity {
    BaseItemEntity {
        premiere_date: premiere,
        ..episode(name, season, number)
    }
}

fn new_series(name: &str) -> BaseItemEntity {
    row(BaseItemKind::Series, name)
}

fn new_track(name: &str, album: &str, disc: Option<i64>, track: Option<i64>) -> BaseItemEntity {
    BaseItemEntity {
        album: Some(album.to_owned()),
        parent_index_number: disc,
        index_number: track,
        ..audio(name)
    }
}

fn pick(descending: bool, ascending_name: &str, descending_name: &str) -> Order {
    order(if descending {
        descending_name
    } else {
        ascending_name
    })
}

fn sorted_names(order: &Order, rows: &[BaseItemEntity]) -> Vec<String> {
    names(&order.order_by(&refs(rows), &no_context()))
}

fn key_names(order: &Order, rows: &[BaseItemEntity], descending: bool) -> Vec<String> {
    names(&sort_by_key(order, &refs(rows), &no_context(), descending))
}

fn assert_order_by_matches_sort_key(order: &Order, rows: &[BaseItemEntity], descending: bool) {
    assert_eq!(
        sorted_names(order, rows),
        key_names(order, rows, descending)
    );
}

fn key(order: &Order, row: &BaseItemEntity) -> SortKey {
    order.sort_key(row, &no_context(), None)
}

fn cmp_keys(order: &Order, a: &BaseItemEntity, b: &BaseItemEntity) -> Ordering {
    compare_keys(order, a, b, &no_context())
}

// ---- ProductionYear ----

#[rstest]
#[case(false, &["NoYear", "Old", "New"])]
#[case(true, &["New", "Old", "NoYear"])]
fn production_year_order_sorts_by_year_and_missing_year_collapses_to_zero(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let items = vec![
        movie_year("Old", Some(1980)),
        movie_year("NoYear", None),
        movie_year("New", Some(2020)),
    ];
    let order = pick(
        descending,
        "ProductionYear Ascending",
        "ProductionYear Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

// ---- CommunityRating ----

#[rstest]
#[case(false, &["Unrated", "Mediocre", "Great"])]
#[case(true, &["Great", "Mediocre", "Unrated"])]
fn community_rating_order_sorts_by_rating_and_unrated_collapses_to_zero(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let items = vec![
        new_movie("Great", None, Some(9.1), None, None, None),
        new_movie("Unrated", None, None, None, None, None),
        new_movie("Mediocre", None, Some(5.4), None, None, None),
    ];
    let order = pick(
        descending,
        "CommunityRating Ascending",
        "CommunityRating Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

// ---- Runtime ----

#[rstest]
#[case(false, &["Unknown", "Short", "Feature", "Epic"])]
#[case(true, &["Epic", "Feature", "Short", "Unknown"])]
fn runtime_order_sorts_by_ticks_and_missing_runtime_collapses_to_zero(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let runtime = |name: &str, minutes: Option<i64>| {
        new_movie(
            name,
            None,
            None,
            minutes.map(|m| m * TICKS_PER_MINUTE),
            None,
            None,
        )
    };
    let items = vec![
        runtime("Feature", Some(95)),
        runtime("Unknown", None),
        runtime("Epic", Some(201)),
        runtime("Short", Some(9)),
    ];
    let order = pick(descending, "Runtime Ascending", "Runtime Descending");
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

#[test]
fn runtime_order_key_is_the_raw_ticks_not_minutes() {
    let feature = new_movie(
        "Feature",
        None,
        None,
        Some(95 * TICKS_PER_MINUTE),
        None,
        None,
    );
    assert_eq!(
        key(&order("Runtime Ascending"), &feature),
        SortKey::Int(95 * TICKS_PER_MINUTE)
    );
}

// ---- DateCreated ----

#[rstest]
#[case(false, &["NeverStamped", "Oldest", "Newest"])]
#[case(true, &["Newest", "Oldest", "NeverStamped"])]
fn date_created_order_sorts_by_date_created_and_unstamped_defaults_to_min_value(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let created =
        |name: &str, date: Option<DateTime<Utc>>| new_movie(name, None, None, None, date, None);
    let items = vec![
        created("Newest", Some(utc_hms(2024, 3, 1, 12, 0, 0))),
        created("NeverStamped", None),
        created("Oldest", Some(utc_hms(2019, 7, 4, 12, 0, 0))),
    ];
    let order = pick(
        descending,
        "DateCreated Ascending",
        "DateCreated Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

#[test]
fn date_created_order_key_keeps_the_time_of_day_truncation_happens_only_in_multi_sort() {
    let evening_at = utc_hms(2024, 3, 1, 21, 30, 0);
    let morning_at = utc_hms(2024, 3, 1, 6, 15, 0);
    let items = vec![
        new_movie("Evening", None, None, None, Some(evening_at), None),
        new_movie("Morning", None, None, None, Some(morning_at), None),
    ];
    let order = order("DateCreated Ascending");
    assert_eq!(sorted_names(&order, &items), ["Morning", "Evening"]);
    let evening_key = key(&order, &items[0]);
    let morning_key = key(&order, &items[1]);
    assert_eq!(evening_key, SortKey::Date(evening_at));
    assert_eq!(morning_key, SortKey::Date(morning_at));
    assert_ne!(evening_key, morning_key);
    assert_eq!(evening_key.simplified(), morning_key.simplified());
}

// ---- LastEpisodeAirDate ----

#[rstest]
#[case(false, &["Uncached", "Stale", "Fresh"])]
#[case(true, &["Fresh", "Stale", "Uncached"])]
fn last_episode_air_date_order_sorts_by_cached_timestamp_and_uncached_series_collapse_to_zero(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let fresh = new_series("Fresh");
    let stale = new_series("Stale");
    let uncached = new_series("Uncached");
    let mut cache = SortCache::default();
    cache
        .last_episode_air_dates
        .insert(id_of(&fresh), 1_700_000_000.0);
    cache
        .last_episode_air_dates
        .insert(id_of(&stale), 1_200_000_000.0);
    let items = vec![stale, uncached, fresh];
    let order = pick(
        descending,
        "LastEpisodeAirDate Ascending",
        "LastEpisodeAirDate Descending",
    );
    let sorted = order.order_by(&refs(&items), &context(Uuid::new_v4(), &cache));
    assert_eq!(names(&sorted), expected);
}

#[test]
fn last_episode_air_date_order_without_the_cache_scores_everything_zero_leaving_the_input_order() {
    let fresh = new_series("Fresh");
    let stale = new_series("Stale");
    let mut cache = SortCache::default();
    cache
        .last_episode_air_dates
        .insert(id_of(&fresh), 1_700_000_000.0);
    cache
        .last_episode_air_dates
        .insert(id_of(&stale), 1_200_000_000.0);
    let items = vec![fresh, stale];
    let order = order("LastEpisodeAirDate Ascending");
    let with_cache = order.order_by(&refs(&items), &context(Uuid::new_v4(), &cache));
    assert_eq!(names(&with_cache), ["Stale", "Fresh"]);
    assert_eq!(sorted_names(&order, &items), ["Fresh", "Stale"]);
}

#[test]
fn last_episode_air_date_order_key_is_the_cached_double_and_zero_when_absent() {
    let series = new_series("Show");
    let mut cache = SortCache::default();
    cache
        .last_episode_air_dates
        .insert(id_of(&series), 1_700_000_000.0);
    let order = order("LastEpisodeAirDate Ascending");
    assert_eq!(
        order.sort_key(&series, &context(Uuid::new_v4(), &cache), None),
        SortKey::Float(1_700_000_000.0)
    );
    assert_eq!(key(&order, &series), SortKey::Float(0.0));
}

// ---- ReleaseDate ----

#[test]
fn release_date_order_uses_day_precision_so_same_day_items_tie_and_keep_input_order() {
    let items = vec![
        movie_premiere("Late", Some(utc_hms(2020, 5, 1, 23, 0, 0))),
        movie_premiere("Early", Some(utc_hms(2020, 5, 1, 1, 0, 0))),
    ];
    assert_eq!(
        sorted_names(&order("ReleaseDate Ascending"), &items),
        ["Late", "Early"]
    );
    assert_eq!(
        sorted_names(&order("ReleaseDate Descending"), &items),
        ["Late", "Early"]
    );
}

#[test]
fn release_date_order_same_day_puts_episodes_before_non_episodes_in_both_directions() {
    let items = vec![
        movie_premiere("Movie", Some(utc_hms(2020, 5, 1, 6, 0, 0))),
        new_episode(
            "Episode",
            Some(1),
            Some(1),
            Some(utc_hms(2020, 5, 1, 22, 0, 0)),
        ),
    ];
    assert_eq!(
        sorted_names(&order("ReleaseDate Ascending"), &items),
        ["Episode", "Movie"]
    );
    assert_eq!(
        sorted_names(&order("ReleaseDate Descending"), &items),
        ["Episode", "Movie"]
    );
}

#[rstest]
#[case(false, &["S1E1", "S1E2", "S2E1", "Movie"])]
#[case(true, &["S2E1", "S1E2", "S1E1", "Movie"])]
fn release_date_order_same_day_then_sorts_by_season_and_episode(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let day = Some(utc(2020, 5, 1));
    let items = vec![
        new_episode("S1E2", Some(1), Some(2), day),
        movie_premiere("Movie", day),
        new_episode("S2E1", Some(2), Some(1), day),
        new_episode("S1E1", Some(1), Some(1), day),
    ];
    let order = pick(
        descending,
        "ReleaseDate Ascending",
        "ReleaseDate Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

#[rstest]
#[case(false, &["NoPremiere", "Old", "New"])]
#[case(true, &["New", "Old", "NoPremiere"])]
fn release_date_order_missing_premiere_date_collapses_to_min_value(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let items = vec![
        movie_premiere("New", Some(utc(2020, 1, 1))),
        movie_premiere("NoPremiere", None),
        movie_premiere("Old", Some(utc(1995, 1, 1))),
    ];
    let order = pick(
        descending,
        "ReleaseDate Ascending",
        "ReleaseDate Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

#[test]
fn release_date_order_key_flips_the_episode_marker_for_descending_so_episodes_stay_first() {
    let day = Some(utc(2020, 5, 1));
    let show = new_episode("Episode", Some(1), Some(1), day);
    let film = movie_premiere("Movie", day);
    assert_eq!(
        cmp_keys(&order("ReleaseDate Ascending"), &show, &film),
        Ordering::Less,
        "ascending: the episode key sorts before the movie key"
    );
    assert_eq!(
        cmp_keys(&order("ReleaseDate Descending"), &show, &film),
        Ordering::Greater,
        "descending: the episode key sorts after the movie key, so reversal puts it first"
    );
}

// ---- TrackNumber ----

#[rstest]
#[case(false, &["A-d1t1", "A-d1t2", "A-d2t1", "B-d1t1"])]
#[case(true, &["B-d1t1", "A-d2t1", "A-d1t2", "A-d1t1"])]
fn track_number_order_sorts_by_album_then_disc_then_track(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let items = vec![
        new_track("A-d2t1", "Alpha", Some(2), Some(1)),
        new_track("B-d1t1", "Beta", Some(1), Some(1)),
        new_track("A-d1t2", "Alpha", Some(1), Some(2)),
        new_track("A-d1t1", "Alpha", Some(1), Some(1)),
    ];
    let order = pick(
        descending,
        "TrackNumber Ascending",
        "TrackNumber Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

#[test]
fn track_number_order_untagged_disc_and_track_collapse_to_zero_and_sort_before_tagged_tracks() {
    let items = vec![
        new_track("Tagged", "Alpha", Some(1), Some(1)),
        new_track("Untagged", "Alpha", None, None),
    ];
    assert_eq!(
        sorted_names(&order("TrackNumber Ascending"), &items),
        ["Untagged", "Tagged"]
    );
    assert_eq!(
        sorted_names(&order("TrackNumber Descending"), &items),
        ["Tagged", "Untagged"]
    );
}

#[test]
fn track_number_order_key_applies_the_natural_comparer_to_the_name_slot() {
    let items = vec![
        new_track("10 Outro", "Alpha", Some(1), Some(0)),
        new_track("2 Interlude", "Alpha", Some(1), Some(0)),
    ];
    let order = order("TrackNumber Ascending");
    assert_eq!(sorted_names(&order, &items), ["2 Interlude", "10 Outro"]);
    assert_eq!(
        key_names(&order, &items, false),
        ["2 Interlude", "10 Outro"]
    );
}

#[test]
fn track_number_order_key_applies_the_natural_comparer_to_the_album_slot() {
    let items = vec![
        new_track("FromTenth", "10 Years", Some(1), Some(1)),
        new_track("FromSecond", "2 Years", Some(1), Some(1)),
    ];
    let order = order("TrackNumber Ascending");
    assert_eq!(sorted_names(&order, &items), ["FromSecond", "FromTenth"]);
    assert_eq!(
        key_names(&order, &items, false),
        ["FromSecond", "FromTenth"]
    );
}

// ---- EpisodeNumber ----

#[rstest]
#[case(false, &["S2E1", "S1E2", "S1E10"])]
#[case(true, &["S1E10", "S1E2", "S2E1"])]
fn episode_number_order_ranks_the_episode_number_above_the_season(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let items = vec![
        episode("S1E10", Some(1), Some(10)),
        episode("S2E1", Some(2), Some(1)),
        episode("S1E2", Some(1), Some(2)),
    ];
    let order = pick(
        descending,
        "EpisodeNumber Ascending",
        "EpisodeNumber Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
    assert_order_by_matches_sort_key(&order, &items, descending);
}

#[test]
fn episode_number_order_same_number_breaks_ties_by_season_then_natural_name() {
    let items = vec![
        episode("10 Later", Some(2), Some(1)),
        episode("2 Earlier", Some(2), Some(1)),
        episode("Season one", Some(1), Some(1)),
    ];
    let order = order("EpisodeNumber Ascending");
    assert_eq!(
        sorted_names(&order, &items),
        ["Season one", "2 Earlier", "10 Later"]
    );
    assert_order_by_matches_sort_key(&order, &items, false);
}

#[test]
fn episode_number_order_non_episodes_and_unnumbered_episodes_collapse_to_zero() {
    let items = vec![
        episode("Numbered", Some(1), Some(5)),
        movie("Movie"),
        episode("Unnumbered", Some(1), None),
    ];
    assert_eq!(
        sorted_names(&order("EpisodeNumber Ascending"), &items),
        ["Movie", "Unnumbered", "Numbered"]
    );
}

#[test]
fn episode_number_order_descending_key_is_not_negated() {
    let third = episode("S3E7", Some(3), Some(7));
    let ascending = order("EpisodeNumber Ascending");
    let descending = order("EpisodeNumber Descending");
    assert_eq!(
        key(&ascending, &third).compare(&key(&descending, &third)),
        Ordering::Equal
    );
    let first = episode("S1E7", Some(1), Some(7));
    assert_eq!(cmp_keys(&ascending, &first, &third), Ordering::Less);
}

// ---- SeasonNumber ----

#[rstest]
#[case(false, &["S1E2", "S1E10", "S2E1"])]
#[case(true, &["S2E1", "S1E10", "S1E2"])]
fn season_number_order_ranks_the_season_above_the_episode(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let items = vec![
        episode("S1E10", Some(1), Some(10)),
        episode("S2E1", Some(2), Some(1)),
        episode("S1E2", Some(1), Some(2)),
    ];
    let order = pick(
        descending,
        "SeasonNumber Ascending",
        "SeasonNumber Descending",
    );
    assert_eq!(sorted_names(&order, &items), expected);
}

#[test]
fn season_number_order_non_episodes_and_unnumbered_seasons_collapse_to_zero() {
    let items = vec![
        episode("Season1", Some(1), Some(1)),
        movie("Movie"),
        episode("NoSeason", None, Some(1)),
    ];
    let order = order("SeasonNumber Ascending");
    assert_eq!(
        sorted_names(&order, &items),
        ["Movie", "NoSeason", "Season1"]
    );
    // A composite key whose primary value is the collapsed season.
    let movie_key = key(&order, &items[1]);
    assert!(matches!(movie_key, SortKey::Tuple(_)));
    assert_eq!(movie_key.simplified(), SortKey::Int(0));
}

#[test]
fn season_number_order_key_carries_the_episode_tie_breaker_like_order_by() {
    let items = vec![
        episode("S1E2", Some(1), Some(2)),
        episode("S1E1", Some(1), Some(1)),
    ];
    let order = order("SeasonNumber Ascending");
    assert_eq!(sorted_names(&order, &items), ["S1E1", "S1E2"]);
    assert_eq!(key_names(&order, &items, false), ["S1E1", "S1E2"]);
}

// ---- Cross-cutting ----

#[test]
fn scalar_order_keys_are_numeric_and_compare_numerically_not_lexically() {
    let lower = new_movie("Lower", Some(999), Some(9.5), Some(9), None, None);
    let higher = new_movie("Higher", Some(1000), Some(10.0), Some(10), None, None);
    assert!(matches!(
        key(&order("ProductionYear Ascending"), &lower),
        SortKey::Int(_)
    ));
    assert!(matches!(
        key(&order("CommunityRating Ascending"), &lower),
        SortKey::Float(_)
    ));
    assert!(matches!(
        key(&order("Runtime Ascending"), &lower),
        SortKey::Int(_)
    ));
    assert!(matches!(
        key(&order("DateCreated Ascending"), &lower),
        SortKey::Date(_)
    ));
    for name in [
        "ProductionYear Ascending",
        "CommunityRating Ascending",
        "Runtime Ascending",
    ] {
        assert_eq!(
            cmp_keys(&order(name), &lower, &higher),
            Ordering::Less,
            "{name}"
        );
    }
}

#[rstest]
#[case("ProductionYear Ascending")]
#[case("ProductionYear Descending")]
#[case("CommunityRating Ascending")]
#[case("CommunityRating Descending")]
#[case("Runtime Ascending")]
#[case("Runtime Descending")]
#[case("DateCreated Ascending")]
#[case("DateCreated Descending")]
#[case("LastEpisodeAirDate Ascending")]
#[case("LastEpisodeAirDate Descending")]
#[case("ReleaseDate Ascending")]
#[case("ReleaseDate Descending")]
#[case("TrackNumber Ascending")]
#[case("TrackNumber Descending")]
#[case("EpisodeNumber Ascending")]
#[case("EpisodeNumber Descending")]
#[case("SeasonNumber Ascending")]
#[case("SeasonNumber Descending")]
fn numeric_and_date_orders_expose_the_exact_names_the_factory_registers(#[case] name: &str) {
    assert_eq!(order(name).name(), name);
}
