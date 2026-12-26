// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/Orders/NameOrderTests.cs`, transliterated. `KeyValue`'s
//! `ComparerBackedKey<string>` assertion becomes `SortKey::Natural`.
//!
//! Left out, because a row is never null:
//! - `GetNameSortValue_NullItem_ThrowsArgumentNullException`
//! - `GetSortValue_SeriesOrders_ThrowOnNullItem`
//! - `GetSortValue_Artist_ThrowsOnNullItem`
//!
//! `ComputeNameIgnoreArticlesSortValue_NullNameAndNullItem` keeps its
//! null-name half.

use rstest::rstest;

use super::*;

fn named(kind: BaseItemKind, name: Option<&str>, sort_name: &str) -> BaseItemEntity {
    BaseItemEntity {
        name: name.map(str::to_owned),
        sort_name: Some(sort_name.to_owned()),
        ..row(kind, "")
    }
}

fn new_movie(name: Option<&str>, sort_name: &str) -> BaseItemEntity {
    named(BaseItemKind::Movie, name, sort_name)
}

fn new_audio(name: Option<&str>, sort_name: &str, artists: &[&str]) -> BaseItemEntity {
    BaseItemEntity {
        artists: (!artists.is_empty()).then(|| artists.join("|")),
        ..named(BaseItemKind::Audio, name, sort_name)
    }
}

fn new_episode(
    name: Option<&str>,
    sort_name: &str,
    series_name: Option<&str>,
    series_id: Option<Uuid>,
) -> BaseItemEntity {
    BaseItemEntity {
        series_name: series_name.map(str::to_owned),
        series_id: series_id.map(guid_to_db),
        ..named(BaseItemKind::Episode, name, sort_name)
    }
}

/// The order's key for the item, read with `cache` and no user.
fn key_of(order_name: &str, item: &BaseItemEntity, cache: Option<&SortCache>) -> SortKey {
    let context = SortContext {
        user: None,
        data: cache.map(|c| c as &dyn SortData),
    };
    order(order_name).sort_key(item, &context, None)
}

fn natural(value: &str) -> SortKey {
    SortKey::Natural(value.to_owned())
}

/// The items in the order, with `cache` and no user.
fn ordered(order_name: &str, items: &[BaseItemEntity], cache: Option<&SortCache>) -> Vec<String> {
    let context = SortContext {
        user: None,
        data: cache.map(|c| c as &dyn SortData),
    };
    names(&order(order_name).order_by(&refs(items), &context))
}

fn series_key(item: &BaseItemEntity, cache: Option<&SortCache>) -> SortKey {
    key_of("SeriesName Ascending", item, cache)
}

fn series_ignore_articles_key(item: &BaseItemEntity, cache: Option<&SortCache>) -> SortKey {
    key_of("SeriesName (Ignore Articles) Ascending", item, cache)
}

// ---- NameSortHelper ----

#[rstest]
#[case("0001 - Whatever", "Track Name")]
#[case("1 - Whatever", "Track Name")]
#[case("12   -   Whatever", "Track Name")]
#[case("0001 -\tWhatever", "Track Name")]
#[case("0001 - ", "Track Name")]
#[case("0001- Whatever", "0001- Whatever")]
#[case("0001 -Whatever", "0001 -Whatever")]
#[case("0001 – Whatever", "0001 – Whatever")]
#[case("0001 -- Whatever", "0001 -- Whatever")]
#[case(" 0001 - Whatever", " 0001 - Whatever")]
#[case("A 0001 - Whatever", "A 0001 - Whatever")]
#[case("Manual Title", "Manual Title")]
#[case("", "Track Name")]
fn get_name_sort_value_audio_falls_back_to_name_only_for_auto_generated_sort_names(
    #[case] sort_name: &str,
    #[case] expected: &str,
) {
    let audio = new_audio(Some("Track Name"), sort_name, &[]);
    assert_eq!(name_sort_value(&audio), expected);
}

#[rstest]
#[case("001 - 0001 - Whatever", "Pilot")]
#[case("0012   -   00034   -   Whatever", "Pilot")]
#[case("01 - 0001 - Whatever", "01 - 0001 - Whatever")]
#[case("001 - 001 - Whatever", "001 - 001 - Whatever")]
#[case("001 - 0001 -Whatever", "001 - 0001 -Whatever")]
#[case("001 - 0001", "001 - 0001")]
#[case("A", "A")]
#[case("", "Pilot")]
fn get_name_sort_value_episode_falls_back_to_name_only_for_auto_generated_sort_names(
    #[case] sort_name: &str,
    #[case] expected: &str,
) {
    let episode = new_episode(Some("Pilot"), sort_name, None, None);
    assert_eq!(name_sort_value(&episode), expected);
}

#[test]
fn get_name_sort_value_auto_generated_patterns_are_scoped_to_their_own_item_type() {
    assert_eq!(
        name_sort_value(&new_movie(Some("Movie Name"), "0001 - Whatever")),
        "0001 - Whatever"
    );
    assert_eq!(
        name_sort_value(&new_movie(Some("Movie Name"), "001 - 0001 - Whatever")),
        "001 - 0001 - Whatever"
    );
    assert_eq!(
        name_sort_value(&new_episode(
            Some("Pilot"),
            "001 - 0001 - Whatever",
            None,
            None
        )),
        "Pilot"
    );
    assert_eq!(
        name_sort_value(&new_episode(Some("Pilot"), "0001 - Whatever", None, None)),
        "0001 - Whatever"
    );
    assert_eq!(
        name_sort_value(&new_audio(Some("Track"), "001 - 0001 - Whatever", &[])),
        "Track"
    );
}

#[test]
fn get_name_sort_value_null_name_returns_empty_string() {
    assert_eq!(name_sort_value(&new_audio(None, "0001 - Gone", &[])), "");
    assert_eq!(
        name_sort_value(&new_episode(None, "001 - 0001 - Gone", None, None)),
        ""
    );
    assert_eq!(name_sort_value(&new_movie(None, "")), "");
}

// ---- NameOrder ----

#[test]
fn order_by_audio_with_auto_generated_sort_names_sorts_alphabetically_by_title_not_by_track_number()
{
    let items = [
        new_audio(Some("Zebra"), "0001 - Zebra", &[]),
        new_audio(Some("Apple"), "0002 - Apple", &[]),
        new_audio(Some("Mango"), "0003 - Mango", &[]),
    ];
    assert_eq!(
        ordered("Name Ascending", &items, None),
        ["Apple", "Mango", "Zebra"]
    );
    assert_eq!(
        ordered("Name Descending", &items, None),
        ["Zebra", "Mango", "Apple"]
    );
}

#[test]
fn order_by_manual_sort_name_overrides_name() {
    let items = [
        new_audio(Some("Apple"), "zz sorted last", &[]),
        new_audio(Some("Zebra"), "aa sorted first", &[]),
    ];
    assert_eq!(ordered("Name Ascending", &items, None), ["Zebra", "Apple"]);
    assert_eq!(ordered("Name Descending", &items, None), ["Apple", "Zebra"]);
}

#[test]
fn order_by_uses_natural_comparer_numbers_numerically_and_first_and_is_case_insensitive() {
    let items = [
        new_movie(Some("Banana"), "Banana"),
        new_movie(Some("10 Things"), "10 Things"),
        new_movie(Some("apple"), "apple"),
        new_movie(Some("2 Fast"), "2 Fast"),
    ];
    assert_eq!(
        ordered("Name Ascending", &items, None),
        ["2 Fast", "10 Things", "apple", "Banana"]
    );
}

#[test]
fn order_by_descending_keeps_input_order_among_equal_keys() {
    let items = [
        new_movie(Some("Alpha"), "same key"),
        new_movie(Some("Beta"), "same key"),
    ];
    assert_eq!(ordered("Name Ascending", &items, None), ["Alpha", "Beta"]);
    assert_eq!(ordered("Name Descending", &items, None), ["Alpha", "Beta"]);
}

#[test]
fn get_sort_key_name_order_descending_returns_the_same_key_as_ascending() {
    let item = new_audio(Some("Track Name"), "0001 - Track Name", &[]);
    assert_eq!(key_of("Name Ascending", &item, None), natural("Track Name"));
    assert_eq!(
        key_of("Name Descending", &item, None),
        natural("Track Name")
    );
}

// ---- NameIgnoreArticlesOrder ----

#[rstest]
#[case("The Matrix", "Matrix")]
#[case("THE MATRIX", "MATRIX")]
#[case("the matrix", "matrix")]
#[case("  The Matrix", "Matrix")]
#[case("The Matrix  ", "Matrix")]
#[case("The   Matrix", "Matrix")]
#[case("A Bug's Life", "A Bug's Life")]
#[case("An Ant", "An Ant")]
#[case("The", "The")]
#[case("Theater", "Theater")]
#[case("The-Matrix", "The-Matrix")]
#[case("Le Fabuleux Destin", "Le Fabuleux Destin")]
#[case("Der Untergang", "Der Untergang")]
#[case("Det Sjunde Inseglet", "Det Sjunde Inseglet")]
#[case("", "")]
#[case("   ", "   ")]
fn compute_name_ignore_articles_sort_value_strips_only_leading_the(
    #[case] name: &str,
    #[case] expected: &str,
) {
    let movie = new_movie(Some(name), "");
    assert_eq!(name_ignore_articles_sort_value(&movie), expected);
}

#[test]
fn compute_name_ignore_articles_sort_value_sort_name_present_is_used_verbatim_with_its_article() {
    let with_sort_name = new_movie(Some("The Matrix"), "The Matrix");
    let without_sort_name = new_movie(Some("The Matrix"), "");
    assert_eq!(
        name_ignore_articles_sort_value(&with_sort_name),
        "The Matrix"
    );
    assert_eq!(
        name_ignore_articles_sort_value(&without_sort_name),
        "Matrix"
    );
}

#[rstest]
#[case("001 - 0001 - The Pilot", "Pilot")]
#[case("0012 - 00034 - The Pilot", "Pilot")]
#[case("01 - 0001 - x", "01 - 0001 - x")]
#[case("001 - 001 - x", "001 - 001 - x")]
#[case("A", "A")]
#[case("", "Pilot")]
fn compute_name_ignore_articles_sort_value_episode_strips_from_name_only_for_auto_generated_sort_names(
    #[case] sort_name: &str,
    #[case] expected: &str,
) {
    let episode = new_episode(Some("The Pilot"), sort_name, None, None);
    assert_eq!(name_ignore_articles_sort_value(&episode), expected);
}

#[test]
fn compute_name_ignore_articles_sort_value_episode_pattern_agrees_with_name_sort_helper() {
    let episode = new_episode(Some("The Pilot"), "001  -  0001  -  The Pilot", None, None);
    assert_eq!(name_sort_value(&episode), "The Pilot");
    assert_eq!(name_ignore_articles_sort_value(&episode), "Pilot");
}

#[test]
fn compute_name_ignore_articles_sort_value_null_name() {
    assert_eq!(name_ignore_articles_sort_value(&new_movie(None, "")), "");
    assert_eq!(
        name_ignore_articles_sort_value(&new_episode(None, "001 - 0001 - x", None, None)),
        ""
    );
}

#[test]
fn order_by_name_ignore_articles_sorts_under_the_stripped_name() {
    let items = [
        new_movie(Some("The Abyss"), ""),
        new_movie(Some("Blade"), ""),
        new_movie(Some("Zodiac"), ""),
    ];
    assert_eq!(
        ordered("Name (Ignore Articles) Ascending", &items, None),
        ["The Abyss", "Blade", "Zodiac"]
    );
    assert_eq!(
        ordered("Name (Ignore Articles) Descending", &items, None),
        ["Zodiac", "Blade", "The Abyss"]
    );
    assert_eq!(
        ordered("Name Ascending", &items, None),
        ["Blade", "The Abyss", "Zodiac"]
    );
}

#[test]
fn get_sort_key_name_ignore_articles_descending_returns_the_same_key_as_ascending() {
    let item = new_movie(Some("The Matrix"), "");
    assert_eq!(
        key_of("Name (Ignore Articles) Ascending", &item, None),
        natural("Matrix")
    );
    assert_eq!(
        key_of("Name (Ignore Articles) Descending", &item, None),
        natural("Matrix")
    );
}

// ---- SeriesNameOrder vs SeriesNameIgnoreArticlesOrder ----

#[test]
fn get_sort_value_both_cache_entries_present_the_two_series_orders_deliberately_disagree() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache
        .series_names
        .insert(series_id, "The IT Crowd".to_owned());
    cache
        .series_sort_names
        .insert(series_id, "IT Crowd, The".to_owned());
    let episode = new_episode(
        Some("Yesterday's Jam"),
        "",
        Some("ignored"),
        Some(series_id),
    );
    assert_eq!(series_key(&episode, Some(&cache)), natural("The IT Crowd"));
    assert_eq!(
        series_ignore_articles_key(&episode, Some(&cache)),
        natural("IT Crowd, The")
    );
}

#[test]
fn get_sort_value_only_cached_series_name_is_stripped_by_the_ignore_articles_variant_only() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache
        .series_names
        .insert(series_id, "The IT Crowd".to_owned());
    let episode = new_episode(Some("Yesterday's Jam"), "", None, Some(series_id));
    assert_eq!(series_key(&episode, Some(&cache)), natural("The IT Crowd"));
    assert_eq!(
        series_ignore_articles_key(&episode, Some(&cache)),
        natural("IT Crowd")
    );
}

#[test]
fn get_sort_value_empty_cached_sort_name_is_skipped_rather_than_used() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache.series_names.insert(series_id, "The Wire".to_owned());
    cache.series_sort_names.insert(series_id, String::new());
    let episode = new_episode(Some("The Target"), "", None, Some(series_id));
    assert_eq!(series_key(&episode, Some(&cache)), natural("The Wire"));
    assert_eq!(
        series_ignore_articles_key(&episode, Some(&cache)),
        natural("Wire")
    );
}

#[test]
fn get_sort_value_series_sort_name_cache_is_used_when_the_display_name_cache_misses() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache
        .series_sort_names
        .insert(series_id, "IT Crowd, The".to_owned());
    let episode = new_episode(Some("Yesterday's Jam"), "", None, Some(series_id));
    assert_eq!(series_key(&episode, Some(&cache)), natural("IT Crowd, The"));
}

#[test]
fn get_sort_value_empty_series_sort_name_cache_falls_through_to_item_properties() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache.series_sort_names.insert(series_id, String::new());
    let episode = new_episode(
        Some("Yesterday's Jam"),
        "",
        Some("The IT Crowd"),
        Some(series_id),
    );
    assert_eq!(series_key(&episode, Some(&cache)), natural("The IT Crowd"));
}

#[test]
fn get_sort_value_empty_series_id_never_consults_the_cache() {
    let mut cache = SortCache::default();
    cache
        .series_names
        .insert(Uuid::nil(), "Wrong Series".to_owned());
    cache
        .series_sort_names
        .insert(Uuid::nil(), "Wrong Series Sort".to_owned());
    let episode = new_episode(
        Some("The Target"),
        "",
        Some("The Real Series"),
        Some(Uuid::nil()),
    );
    assert_eq!(
        series_key(&episode, Some(&cache)),
        natural("The Real Series")
    );
    assert_eq!(
        series_ignore_articles_key(&episode, Some(&cache)),
        natural("Real Series")
    );
}

#[test]
fn get_sort_value_item_sort_name_wins_over_series_name_and_keeps_its_article() {
    let episode = new_episode(Some("Pilot"), "The Manual Title", Some("Zeta Series"), None);
    assert_eq!(series_key(&episode, None), natural("The Manual Title"));
    assert_eq!(
        series_ignore_articles_key(&episode, None),
        natural("The Manual Title")
    );
}

#[test]
fn get_sort_value_no_cache_and_no_sort_name_reads_series_name_by_reflection() {
    let episode = new_episode(Some("Pilot"), "", Some("The Wire"), None);
    assert_eq!(series_key(&episode, None), natural("The Wire"));
    assert_eq!(series_ignore_articles_key(&episode, None), natural("Wire"));
}

#[test]
fn get_sort_value_item_without_series_name_property_returns_empty_string() {
    let movie = new_movie(Some("Casablanca"), "");
    assert_eq!(series_key(&movie, Some(&SortCache::default())), natural(""));
    assert_eq!(series_ignore_articles_key(&movie, None), natural(""));
}

#[test]
fn get_sort_key_series_name_descending_matches_ascending_across_every_fallback_branch() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache
        .series_names
        .insert(series_id, "The IT Crowd".to_owned());
    cache
        .series_sort_names
        .insert(series_id, "IT Crowd, The".to_owned());
    let samples = [
        new_episode(Some("Cached"), "", None, Some(series_id)),
        new_episode(Some("SortName"), "Manual", Some("Series"), None),
        new_episode(Some("Reflected"), "", Some("The Wire"), None),
        new_movie(Some("No Series"), ""),
    ];
    for item in &samples {
        assert_eq!(
            key_of("SeriesName Ascending", item, Some(&cache)),
            key_of("SeriesName Descending", item, Some(&cache))
        );
        assert_eq!(
            key_of("SeriesName (Ignore Articles) Ascending", item, Some(&cache)),
            key_of(
                "SeriesName (Ignore Articles) Descending",
                item,
                Some(&cache)
            )
        );
    }
}

#[test]
fn order_by_series_name_uses_the_cache_and_reverses_under_descending() {
    let alien = Uuid::new_v4();
    let bosch = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache.series_names.insert(alien, "The Alienist".to_owned());
    cache.series_names.insert(bosch, "Bosch".to_owned());
    let items = [
        new_episode(Some("A1"), "", None, Some(alien)),
        new_episode(Some("B1"), "", None, Some(bosch)),
    ];
    assert_eq!(
        ordered("SeriesName Ascending", &items, Some(&cache)),
        ["B1", "A1"]
    );
    assert_eq!(
        ordered("SeriesName Descending", &items, Some(&cache)),
        ["A1", "B1"]
    );
    assert_eq!(
        ordered(
            "SeriesName (Ignore Articles) Ascending",
            &items,
            Some(&cache)
        ),
        ["A1", "B1"]
    );
    assert_eq!(
        ordered(
            "SeriesName (Ignore Articles) Descending",
            &items,
            Some(&cache)
        ),
        ["B1", "A1"]
    );
}

#[test]
fn order_by_series_name_without_the_cache_overload_ignores_the_cache_entirely() {
    let series_id = Uuid::new_v4();
    let mut cache = SortCache::default();
    cache
        .series_names
        .insert(series_id, "Zzz Cached".to_owned());
    let items = [
        new_episode(Some("Pilot"), "", Some("Aaa Reflected"), Some(series_id)),
        new_episode(Some("Other"), "", Some("Mmm Other"), None),
    ];
    assert_eq!(
        ordered("SeriesName Ascending", &items, None),
        ["Pilot", "Other"]
    );
    assert_eq!(
        ordered("SeriesName Ascending", &items, Some(&cache)),
        ["Other", "Pilot"]
    );
}

// ---- ArtistOrder ----

#[test]
fn get_sort_value_artist_uses_the_first_listed_artist_not_the_alphabetically_first() {
    let audio = new_audio(Some("Track"), "", &["Zed Leppelin", "Alpha Guest"]);
    assert_eq!(
        key_of("Artist Ascending", &audio, None),
        natural("Zed Leppelin")
    );
    assert_eq!(
        key_of("Artist Descending", &audio, None),
        natural("Zed Leppelin")
    );
}

#[test]
fn get_sort_value_artist_returns_empty_string_when_there_is_no_artist() {
    let movie = new_movie(Some("Casablanca"), "");
    assert_eq!(
        key_of("Artist Ascending", &new_audio(Some("Track"), "", &[]), None),
        natural("")
    );
    assert_eq!(key_of("Artist Ascending", &movie, None), natural(""));
    assert_eq!(key_of("Artist Descending", &movie, None), natural(""));
}

#[test]
fn order_by_artist_sorts_by_first_artist_and_puts_artistless_items_first_ascending() {
    let items = [
        new_audio(Some("beta track"), "", &["beta artist"]),
        new_audio(Some("no artist"), "", &[]),
        new_audio(Some("alpha track"), "", &["Alpha Artist"]),
    ];
    assert_eq!(
        ordered("Artist Ascending", &items, None),
        ["no artist", "alpha track", "beta track"]
    );
    assert_eq!(
        ordered("Artist Descending", &items, None),
        ["beta track", "alpha track", "no artist"]
    );
}
