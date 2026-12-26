// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `WeaveBumpersTests`, `ForUserTests`, `PlaylistUserResolverTests` and
//! `MediaTypesKeyTests`, transliterated, with Ferrofin's own tests of the
//! other pure helpers. None is left out. `ForUser`'s `Assert.Same` on the
//! custom images becomes equality: the scoped copy owns its map.

pub(crate) mod refresh;

use std::collections::{HashMap, HashSet};

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::{BaseItemKind, MediaType};
use indexmap::IndexMap;
use rstest::rstest;
use uuid::Uuid;

use super::*;
use crate::smart_lists::model::{BumperConfigDto, Expression, ExpressionSet, SmartPlaylistDto};

// ---- WeaveBumpersTests ----

/// A label of 16 characters or fewer as a GUID (`new Guid(bytes)`), so
/// assertions compare readable strings.
fn id(label: &str) -> Uuid {
    let mut bytes = [b' '; 16];
    bytes[..label.len()].copy_from_slice(label.as_bytes());
    Uuid::from_bytes_le(bytes)
}

fn label(id: Uuid) -> String {
    String::from_utf8_lossy(&id.to_bytes_le())
        .trim_end()
        .to_owned()
}

fn ids(labels: &[&str]) -> Vec<Uuid> {
    labels.iter().map(|l| id(l)).collect()
}

fn seq(prefix: &str, n: usize) -> Vec<Uuid> {
    (1..=n).map(|i| id(&format!("{prefix}{i}"))).collect()
}

fn labels(ids: &[Uuid]) -> Vec<String> {
    ids.iter().map(|i| label(*i)).collect()
}

/// The weave before multi-bumper breaks (one bumper per break, one pool).
fn legacy_weave(main: &[Uuid], bumpers: &[Uuid], interval: usize) -> Vec<Uuid> {
    let mut result = Vec::new();
    let mut bumper_index = 0;
    for (i, item) in main.iter().enumerate() {
        result.push(*item);
        let is_last = i + 1 == main.len();
        if !is_last && (i + 1) % interval == 0 {
            result.push(bumpers[bumper_index % bumpers.len()]);
            bumper_index += 1;
        }
    }
    result
}

#[test]
fn single_pool_break_size_one_reproduces_pre_542_weave_exactly() {
    for main_count in 0..=12 {
        for pool_size in 1..=5 {
            for interval in 1..=5 {
                let main = seq("M", main_count);
                let pool = seq("B", pool_size);
                assert_eq!(
                    legacy_weave(&main, &pool, interval),
                    weave_bumpers(&main, std::slice::from_ref(&pool), interval, 1)
                );
            }
        }
    }
}

#[test]
fn single_pool_break_size_one_matches_documented_worked_example() {
    let woven = weave_bumpers(&seq("M", 6), &[seq("B", 4)], 1, 1);
    assert_eq!(
        labels(&woven),
        [
            "M1", "B1", "M2", "B2", "M3", "B3", "M4", "B4", "M5", "B1", "M6"
        ]
    );
}

#[test]
fn break_size_three_single_pool_draws_consecutively() {
    let woven = weave_bumpers(&seq("M", 3), &[seq("B", 6)], 1, 3);
    assert_eq!(
        labels(&woven),
        ["M1", "B1", "B2", "B3", "M2", "B4", "B5", "B6", "M3"]
    );
}

#[test]
fn break_size_larger_than_pool_wraps_within_and_across_breaks() {
    let woven = weave_bumpers(&seq("M", 3), &[ids(&["B1", "B2"])], 1, 3);
    assert_eq!(
        labels(&woven),
        ["M1", "B1", "B2", "B1", "M2", "B2", "B1", "B2", "M3"]
    );
}

#[test]
fn two_pools_take_turns_and_restart_at_first_pool_each_break() {
    let woven = weave_bumpers(&seq("M", 5), &[seq("I", 3), seq("C", 3)], 1, 3);
    assert_eq!(
        labels(&woven),
        [
            "M1", "I1", "C1", "I2", "M2", "I3", "C2", "I1", "M3", "I2", "C3", "I3", "M4", "I1",
            "C1", "I2", "M5"
        ]
    );
}

/// Break size 3 over 2 non-empty pools: the third slot goes back to the
/// first pool only when the rotation counts the non-empty pools.
#[rstest]
#[case(0)]
#[case(1)]
fn empty_pool_is_dropped_from_rotation(#[case] empty_index: usize) {
    let mut pools = vec![ids(&["I1", "I2"]), ids(&["C1", "C2"])];
    pools.insert(empty_index, Vec::new());
    let woven = weave_bumpers(&seq("M", 3), &pools, 1, 3);
    assert_eq!(
        labels(&woven),
        ["M1", "I1", "C1", "I2", "M2", "I1", "C2", "I2", "M3"]
    );
}

#[test]
fn only_one_non_empty_pool_behaves_like_single_pool() {
    let woven = weave_bumpers(&seq("M", 3), &[Vec::new(), seq("B", 3)], 1, 2);
    assert_eq!(labels(&woven), ["M1", "B1", "B2", "M2", "B3", "B1", "M3"]);
}

#[test]
fn all_pools_empty_returns_main_items_unchanged() {
    let woven = weave_bumpers(&seq("M", 3), &[Vec::new(), Vec::new()], 1, 2);
    assert_eq!(labels(&woven), ["M1", "M2", "M3"]);
}

#[test]
fn single_main_item_gets_no_break() {
    let woven = weave_bumpers(&ids(&["M1"]), &[ids(&["I1"]), ids(&["C1"])], 1, 3);
    assert_eq!(labels(&woven), ["M1"]);
}

#[test]
fn empty_main_list_returns_empty() {
    let woven = weave_bumpers(&[], &[ids(&["B1"])], 1, 3);
    assert_eq!(woven, Vec::<Uuid>::new());
}

#[test]
fn no_break_after_final_item_when_count_is_multiple_of_interval() {
    let woven = weave_bumpers(&seq("M", 4), &[seq("B", 3)], 2, 2);
    assert_eq!(labels(&woven), ["M1", "M2", "B1", "B2", "M3", "M4"]);
}

#[test]
fn more_pools_than_break_size_later_pools_never_play() {
    let woven = weave_bumpers(
        &seq("M", 3),
        &[ids(&["A1"]), ids(&["B1"]), ids(&["C1"])],
        1,
        2,
    );
    assert_eq!(labels(&woven), ["M1", "A1", "B1", "M2", "A1", "B1", "M3"]);
}

#[test]
fn an_interval_of_zero_weaves_nothing() {
    // Ferrofin's own: upstream divides by the interval.
    let woven = weave_bumpers(&seq("M", 3), &[seq("B", 2)], 0, 2);
    assert_eq!(labels(&woven), ["M1", "M2", "M3"]);
}

fn split(
    sorted: &[Uuid],
    mappings: Option<&HashMap<Uuid, Vec<usize>>>,
    group_count: usize,
    main: &[Uuid],
    unresolved: &[Uuid],
) -> (Vec<Vec<String>>, usize) {
    let main: HashSet<Uuid> = main.iter().copied().collect();
    let (pools, unmapped) =
        split_bumper_pools(sorted.iter().copied(), mappings, group_count, &main, |id| {
            !unresolved.contains(&id)
        });
    (pools.iter().map(|p| labels(p)).collect(), unmapped)
}

#[test]
fn split_without_mappings_puts_every_id_in_one_pool_in_order() {
    let (pools, unmapped) = split(&ids(&["B3", "B1", "B2"]), None, 3, &[], &[]);
    assert_eq!(pools, [["B3", "B1", "B2"]]);
    assert_eq!(unmapped, 0);
}

#[test]
fn split_by_original_group_index_item_in_both_groups_joins_both_pools() {
    let mappings = HashMap::from([
        (id("I1"), vec![0]),
        (id("X1"), vec![0, 2]),
        (id("C1"), vec![2]),
    ]);
    // Group 1 matched nothing: its pool stays empty rather than shifting
    // group 2 down.
    let (pools, unmapped) = split(&ids(&["C1", "X1", "I1"]), Some(&mappings), 3, &[], &[]);
    assert_eq!(
        pools,
        vec![vec!["X1", "I1"], Vec::<&str>::new(), vec!["C1", "X1"]]
    );
    assert_eq!(unmapped, 0);
}

#[test]
fn split_unmapped_id_is_left_out_and_counted() {
    let mappings = HashMap::from([(id("I1"), vec![0]), (id("C1"), vec![1])]);
    let (pools, unmapped) = split(&ids(&["I1", "U1", "C1"]), Some(&mappings), 2, &[], &[]);
    assert_eq!(pools, [["I1"], ["C1"]]);
    assert_eq!(unmapped, 1);
}

#[test]
fn split_skips_main_ids_unresolved_ids_and_repeats() {
    let mappings = HashMap::from([
        (id("I1"), vec![0]),
        (id("M1"), vec![0]),
        (id("V1"), vec![1]),
        (id("C1"), vec![1]),
    ]);
    let (pools, unmapped) = split(
        &ids(&["I1", "M1", "V1", "C1", "I1"]),
        Some(&mappings),
        2,
        &ids(&["M1"]),
        &ids(&["V1"]),
    );
    assert_eq!(pools, [["I1"], ["C1"]]);
    assert_eq!(unmapped, 0);
}

#[test]
fn legacy_bumper_json_without_new_fields_defaults_to_one_bumper_merged_pool() {
    let dto: SmartPlaylistDto = serde_json::from_str(
        r#"{"Name":"Legacy","Bumpers":{"ExpressionSets":[],"MediaTypes":["Video"],"BumperOrder":"Name","Interval":3}}"#,
    )
    .expect("legacy bumper JSON");
    let bumpers = dto.bumpers.expect("bumpers");
    assert_eq!(bumpers.break_size, 1);
    assert!(!bumpers.alternate_rule_groups);
}

// ---- ForUserTests ----

#[test]
fn for_user_carries_identity_and_custom_images() {
    let images = IndexMap::from([("Primary".to_owned(), "primary.png".to_owned())]);
    let mut playlist = SmartPlaylistDto::new("Weekend");
    playlist.common.id = Some("3c2bd357-054f-486b-8bdf-56f7cb7cc045".to_owned());
    playlist.common.user_id = Some("owner".to_owned());
    playlist.jellyfin_playlist_id = Some("first-users-playlist".to_owned());
    playlist.common.custom_images = Some(images.clone());
    let mapping = UserPlaylistMapping {
        user_id: "second".to_owned(),
        jellyfin_playlist_id: Some("second-users-playlist".to_owned()),
    };

    let scoped = for_user(&playlist, &mapping);

    assert_eq!(scoped.common.id, playlist.common.id);
    assert_eq!(scoped.common.name, "Weekend");
    assert_eq!(scoped.common.user_id.as_deref(), Some("second"));
    assert_eq!(
        scoped.jellyfin_playlist_id.as_deref(),
        Some("second-users-playlist")
    );
    assert_eq!(scoped.common.custom_images, Some(images));
}

// ---- PlaylistUserResolverTests ----

const USER_B: &str = "7b24d53e-5007-4667-b8c5-376e00983e9e";
const USER_C: &str = "3a8091f3-4d99-4ed4-99a6-2b1fe8fe0000";

fn guid(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("guid")
}

fn playlist_with(rule: Option<Expression>, bumper_rule: Option<Expression>) -> SmartPlaylistDto {
    let mut playlist = SmartPlaylistDto::new("Test");
    playlist.common.expression_sets =
        Some(rule.map_or_else(Vec::new, |r| vec![ExpressionSet::of(vec![r])]));
    playlist.bumpers = bumper_rule.map(|r| BumperConfigDto {
        expression_sets: Some(vec![ExpressionSet::of(vec![r])]),
        ..BumperConfigDto::default()
    });
    playlist
}

fn pinned_to(user: &str, dashed: bool) -> Expression {
    let user = guid(user);
    let mut rule = Expression::new("IsFavorite", "Equal", "true");
    rule.user_id = Some(if dashed {
        user.hyphenated().to_string()
    } else {
        user.simple().to_string()
    });
    rule.include_parent_favorite = Some(true);
    rule
}

#[rstest]
#[case(true)]
#[case(false)]
fn rule_pinned_to_a_triggering_user_is_pinned_whatever_the_id_format(#[case] dashed: bool) {
    let triggering = [normalize_uuid(guid(USER_B))];
    assert!(has_rule_pinned_to_any_user(
        &playlist_with(Some(pinned_to(USER_B, dashed)), None),
        &triggering
    ));
}

#[test]
fn bumper_rule_pinned_to_a_triggering_user_is_pinned() {
    assert!(has_rule_pinned_to_any_user(
        &playlist_with(None, Some(pinned_to(USER_B, true))),
        &[normalize_uuid(guid(USER_B))]
    ));
}

#[test]
fn rules_without_a_user_or_pinned_to_another_user_are_not_pinned() {
    let triggering = [normalize_uuid(guid(USER_B))];
    // No UserId: each copy reads its own user's data.
    assert!(!has_rule_pinned_to_any_user(
        &playlist_with(Some(Expression::new("IsFavorite", "Equal", "true")), None),
        &triggering
    ));
    assert!(!has_rule_pinned_to_any_user(
        &playlist_with(Some(pinned_to(USER_C, true)), None),
        &triggering
    ));
    assert!(!has_rule_pinned_to_any_user(
        &playlist_with(None, None),
        &triggering
    ));
}

// ---- MediaTypesKeyTests ----

fn list(rules: Vec<Expression>) -> SmartPlaylistDto {
    let mut playlist = SmartPlaylistDto::new("Test");
    playlist.common.expression_sets = Some(vec![ExpressionSet::of(rules)]);
    playlist
}

fn types(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn library_name_rule_gets_its_own_pool() {
    let plain = list(vec![Expression::new("Name", "Contains", "a")]);
    let library_name = list(vec![Expression::new("LibraryName", "Equal", "Movies")]);
    assert_ne!(
        MediaTypesKey::create(&types(&["Movie"]), Some(&plain.common)),
        MediaTypesKey::create(&types(&["Movie"]), Some(&library_name.common))
    );
}

#[test]
fn lists_with_the_same_pool_query_share_the_key() {
    let a = list(vec![Expression::new("LibraryName", "Equal", "Movies")]);
    let b = list(vec![Expression::new("libraryname", "NotEqual", "Kids")]);
    let key_a = MediaTypesKey::create(&types(&["Movie", "Episode"]), Some(&a.common));
    let key_b = MediaTypesKey::create(&types(&["Episode", "Movie"]), Some(&b.common));
    assert_eq!(key_a, key_b);
    let hash = |key: &MediaTypesKey| {
        use std::hash::{BuildHasher, BuildHasherDefault};
        BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default().hash_one(key)
    };
    assert_eq!(hash(&key_a), hash(&key_b));
}

// ---- Ferrofin's own ----

#[test]
fn the_key_dedups_and_names_its_flags() {
    let mut playlist = list(vec![{
        let mut rule = Expression::new("Collections", "Contains", "x");
        rule.include_episodes_within_series = Some(true);
        rule
    }]);
    playlist.common.include_extras = true;
    let key = MediaTypesKey::create(
        &types(&["Movie", "Episode", "Movie"]),
        Some(&playlist.common),
    );
    assert_eq!(
        key.to_string(),
        "Episode,Movie[CollectionsExpansion][IncludeExtras]"
    );
    assert!(key.contains_type("Movie"));
    assert!(!key.contains_type("Audio"));
    assert_eq!(
        MediaTypesKey::create(&[], Some(&playlist.common)).to_string(),
        ""
    );
}

#[rstest]
#[case(&["Series"], "Series media type is not supported for Playlists. Use Episode media type, or create a Collection instead.")]
#[case(&["Movie", "Season"], "Season media type is not supported for Playlists. Use Episode media type, or create a Collection instead.")]
#[case(&["MusicAlbum"], "MusicAlbum media type is not supported for Playlists. Use Audio media type, or create a Collection instead.")]
#[case(&["LiveTvChannel"], "LiveTvChannel media type is not supported for Playlists. Jellyfin playlists cannot contain Live TV channels - create a Collection instead.")]
fn collection_only_media_types_are_refused(#[case] media: &[&str], #[case] message: &str) {
    assert_eq!(
        validate_unsupported_media_types(&types(media), "P"),
        Err(MediaTypeError::Unsupported(message.to_owned()))
    );
}

#[test]
fn a_playlist_needs_a_media_type() {
    assert_eq!(validate_unsupported_media_types(&[], "P"), Ok(()));
    assert_eq!(
        validate_playlist_media_types(&[], "P"),
        Err(MediaTypeError::NoneSelected)
    );
    assert_eq!(
        validate_playlist_media_types(&types(&["Movie"]), "P"),
        Ok(())
    );
}

#[test]
fn media_types_select_their_kinds_and_collections_expansion_adds_series() {
    let plain = list(vec![]);
    assert_eq!(
        base_item_kinds_from_media_types(&types(&["Episode", "Movie"]), Some(&plain.common)),
        Ok(vec![BaseItemKind::Episode, BaseItemKind::Movie])
    );
    let mut rule = Expression::new("Collections", "Contains", "x");
    rule.include_episodes_within_series = Some(true);
    let expanding = list(vec![rule]);
    assert_eq!(
        base_item_kinds_from_media_types(&types(&["Episode"]), Some(&expanding.common)),
        Ok(vec![BaseItemKind::Episode, BaseItemKind::Series])
    );
    assert_eq!(
        base_item_kinds_from_media_types(&types(&["Nope"]), None),
        Err(MediaTypeError::NoneValid)
    );
}

#[rstest]
#[case(&["Audio", "AudioBook"], MediaType::Audio)]
#[case(&["Movie", "Episode"], MediaType::Video)]
#[case(&["Movie", "Audio"], MediaType::Audio)]
#[case(&[], MediaType::Audio)]
fn the_playlist_media_type_follows_its_media(#[case] media: &[&str], #[case] expected: MediaType) {
    let mut playlist = SmartPlaylistDto::new("P");
    playlist.common.media_types = types(media);
    assert_eq!(determine_playlist_media_type(&playlist), expected);
}

#[test]
fn all_users_expand_to_one_mapping_each_keeping_their_playlists() {
    let users = sort_users([
        (USER_C, "zed"),
        (USER_B, "Amy"),
        ("00000000-0000-0000-0000-000000000000", "nobody"),
        ("not a guid", "broken"),
    ]);
    assert_eq!(users, [guid(USER_B), guid(USER_C)]);
    let mut playlist = SmartPlaylistDto::new("P");
    playlist.all_users = true;
    playlist.public = true;
    playlist.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: USER_C.to_owned(),
        jellyfin_playlist_id: Some("kept".to_owned()),
    }]);
    expand_all_users(&mut playlist, &users);
    let mappings = playlist.user_playlists.as_deref().expect("mappings");
    assert_eq!(mappings.len(), 2);
    assert_eq!(mappings[0].user_id, normalize_uuid(guid(USER_B)));
    assert_eq!(mappings[0].jellyfin_playlist_id, None);
    assert_eq!(mappings[1].user_id, normalize_uuid(guid(USER_C)));
    assert_eq!(mappings[1].jellyfin_playlist_id.as_deref(), Some("kept"));
    assert!(!playlist.public);
}

#[test]
fn effective_users_come_from_all_users_the_mappings_or_the_owner() {
    let mut playlist = SmartPlaylistDto::new("P");
    playlist.common.user_id = Some(USER_B.to_owned());
    assert_eq!(
        effective_user_ids(&playlist, None),
        HashSet::from([normalize_uuid(guid(USER_B))])
    );
    playlist.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: USER_C.to_uppercase(),
        jellyfin_playlist_id: None,
    }]);
    assert_eq!(
        effective_user_ids(&playlist, None),
        HashSet::from([normalize_uuid(guid(USER_C))])
    );
    assert_eq!(
        find_mapping(&playlist, &guid(USER_C).simple().to_string()).map(|m| m.user_id.as_str()),
        Some(USER_C.to_uppercase().as_str())
    );
    assert!(find_mapping(&playlist, USER_B).is_none());
    playlist.all_users = true;
    let all = [guid(USER_B), guid(USER_C)];
    assert_eq!(effective_user_ids(&playlist, Some(&all)).len(), 2);
}

#[rstest]
#[case(Some(USER_B), true)]
#[case(Some("00000000-0000-0000-0000-000000000000"), false)]
#[case(Some("not a guid"), false)]
#[case(Some(""), false)]
#[case(None, false)]
fn the_legacy_user_parses_or_is_none(#[case] user_id: Option<&str>, #[case] some: bool) {
    let mut playlist = SmartPlaylistDto::new("P");
    playlist.common.user_id = user_id.map(str::to_owned);
    assert_eq!(playlist_user_id(&playlist).is_some(), some);
}

#[test]
fn user_ids_normalize_to_the_n_form() {
    assert_eq!(
        normalize_user_id(USER_B),
        "7b24d53e50074667b8c5376e00983e9e"
    );
    assert_eq!(normalize_user_id("someone"), "someone");
}

#[test]
fn aggregate_metadata_sums_runtimes_and_merges_values() {
    let child = |ticks: Option<i64>, folder: bool, genres: &str, studios: &str| BaseItemEntity {
        run_time_ticks: ticks,
        is_folder: folder,
        genres: Some(genres.to_owned()),
        studios: Some(studios.to_owned()),
        ..BaseItemEntity::default()
    };
    let children = [
        child(Some(10), false, "Drama|Comedy", "A"),
        child(Some(100), true, "drama|Horror", ""),
        child(None, false, "", "a|B"),
        child(Some(5), false, "Comedy", "B"),
    ];
    let open = aggregate_metadata(&children, false, &[]);
    assert_eq!(open.run_time_ticks, 15);
    assert_eq!(
        open.genres.as_deref(),
        Some(&["Drama".to_owned(), "Comedy".to_owned(), "Horror".to_owned()][..])
    );
    assert_eq!(
        open.studios.as_deref(),
        Some(&["A".to_owned(), "B".to_owned()][..])
    );
    assert!(open.update_rating);

    let genres_locked = aggregate_metadata(&children, false, &["Genres".to_owned()]);
    assert_eq!(genres_locked.genres, None);
    assert!(genres_locked.studios.is_some());

    let locked = aggregate_metadata(&children, true, &[]);
    assert_eq!(locked.run_time_ticks, 15);
    assert_eq!(
        (locked.genres, locked.studios, locked.update_rating),
        (None, None, false)
    );
}
