// SPDX-License-Identifier: AGPL-3.0-only
//
// Transliterated from jellyfin-smartlists-plugin's `Jellyfin.Plugin.SmartLists.Tests/Core/
// SavedListJsonTests.cs` (first shipped in v12.4.0.4-rc; every case kept here exercises code that
// is unchanged from the v12.3.1.0 pin), Copyright (c) jyourstone and the SmartLists contributors,
// AGPL-3.0. The C# expected values are the oracle.

use rstest::rstest;

use super::*;

fn schedule(json_day: &str) -> Result<Schedule, serde_json::Error> {
    serde_json::from_str(&format!(
        r#"{{ "Trigger": "Weekly", "DayOfWeek": {json_day} }}"#
    ))
}

// ---- Schedule.DayOfWeek -------------------------------------------------------------------

#[rstest]
#[case("0", DayOfWeek::Sunday)]
#[case("5", DayOfWeek::Friday)]
#[case("6", DayOfWeek::Saturday)]
#[case("\"Friday\"", DayOfWeek::Friday)]
#[case("\"monday\"", DayOfWeek::Monday)]
fn day_of_week_reads_numbers_and_the_day_names_older_versions_wrote(
    #[case] json: &str,
    #[case] expected: DayOfWeek,
) {
    assert_eq!(schedule(json).expect("reads").day_of_week, Some(expected));
}

#[test]
fn day_of_week_null_or_missing_is_no_day() {
    let null: Schedule =
        serde_json::from_str(r#"{ "Trigger": "Daily", "DayOfWeek": null }"#).expect("reads");
    assert_eq!(null.day_of_week, None);
    let missing: Schedule = serde_json::from_str(r#"{ "Trigger": "Daily" }"#).expect("reads");
    assert_eq!(missing.day_of_week, None);
}

#[rstest]
#[case("7")]
#[case("-1")]
#[case("\"Someday\"")]
#[case("\"\"")]
#[case("true")]
#[case("{}")]
#[case("[5]")]
#[case("5.5")]
fn day_of_week_anything_else_is_refused(#[case] json: &str) {
    assert!(schedule(json).is_err(), "{json}");
}

#[test]
fn day_of_week_is_written_as_a_number() {
    let json = to_stj_string(&Schedule {
        trigger: ScheduleTrigger::Weekly,
        day_of_week: Some(DayOfWeek::Friday),
        ..Schedule::default()
    })
    .expect("writes");
    assert!(json.contains("\"DayOfWeek\": 5"), "{json}");
}

/// Unset fields are left out of the file, and every trigger's fields survive a
/// save and load.
#[test]
fn schedules_round_trip_and_omit_unset_fields() {
    let schedules = vec![
        Schedule {
            trigger: ScheduleTrigger::Daily,
            time: Some(TimeSpan::from_hms(15, 30, 0)),
            ..Schedule::default()
        },
        Schedule {
            trigger: ScheduleTrigger::Weekly,
            day_of_week: Some(DayOfWeek::Sunday),
            time: Some(TimeSpan::from_hms(4, 0, 0)),
            ..Schedule::default()
        },
        Schedule {
            trigger: ScheduleTrigger::Monthly,
            day_of_month: Some(31),
            time: Some(TimeSpan::default()),
            ..Schedule::default()
        },
        Schedule {
            trigger: ScheduleTrigger::Yearly,
            month: Some(2),
            day_of_month: Some(29),
            time: Some(TimeSpan::from_hms(23, 59, 0)),
            ..Schedule::default()
        },
        Schedule {
            trigger: ScheduleTrigger::Interval,
            interval: Some(TimeSpan::from_hms(6, 0, 0)),
            action: Some(ScheduleAction::Disable),
            ..Schedule::default()
        },
    ];

    let json = to_stj_string(&schedules).expect("writes");
    let read: Vec<Schedule> = serde_json::from_str(&json).expect("reads");

    assert_eq!(to_stj_string(&read).expect("writes"), json);
    assert!(!json.contains("null"), "{json}");
    assert!(json.contains("\"Action\": \"Disable\""), "{json}");
    assert!(json.contains("\"Interval\": \"06:00:00\""), "{json}");
    assert_eq!(read[0].action, None);
}

// ---- The abstract list type ---------------------------------------------------------------

#[rstest]
#[case("\"Collection\"", SmartListType::Collection)]
#[case("\"collection\"", SmartListType::Collection)]
#[case("\"Playlist\"", SmartListType::Playlist)]
#[case("1", SmartListType::Collection)]
#[case("0", SmartListType::Playlist)]
fn list_type_is_picked_from_type_as_name_or_number(
    #[case] type_json: &str,
    #[case] expected: SmartListType,
) {
    let value =
        serde_json::from_str(&format!(r#"{{ "Type": {type_json}, "Name": "x" }}"#)).expect("json");
    assert_eq!(
        SmartListDto::from_json_value(value)
            .expect("reads")
            .list_type(),
        expected
    );
}

#[test]
fn list_type_property_name_is_matched_whatever_its_case() {
    let value = serde_json::json!({ "Name": "x", "type": "Collection" });
    assert_eq!(
        SmartListDto::from_json_value(value)
            .expect("reads")
            .list_type(),
        SmartListType::Collection
    );
}

/// A request body must say what it is: the converter never guesses. (Files on
/// disk are read differently: `store::tests`.)
#[rstest]
#[case(r#"{ "Name": "x" }"#, "missing required Type")]
#[case(
    r#"{ "Type": "Smart", "Name": "x" }"#,
    "must be either a string or numeric"
)]
#[case(r#"{ "Type": 2, "Name": "x" }"#, "'2' is not supported")]
#[case(r#"{ "Type": "2", "Name": "x" }"#, "'2' is not supported")]
#[case(
    r#"{ "Type": null, "Name": "x" }"#,
    "must be either a string or numeric"
)]
#[case(
    r#"{ "Type": true, "Name": "x" }"#,
    "must be either a string or numeric"
)]
fn list_type_missing_or_unknown_is_refused(#[case] json: &str, #[case] message: &str) {
    let error = SmartListDto::from_json_value(serde_json::from_str(json).expect("json"))
        .expect_err("refused");
    assert!(error.to_string().contains(message), "{error}");
}

#[test]
fn collection_round_trips_as_the_abstract_type() {
    let mut collection = SmartCollectionDto::new("Kids");
    collection.common.id = Some(uuid::Uuid::new_v4().to_string());
    collection.common.set_media_types(["Movie", "Series"]);
    collection.jellyfin_collection_id = Some(uuid::Uuid::new_v4().simple().to_string());
    collection.common.group_into_collections = true;
    collection.common.schedules = Some(vec![Schedule {
        trigger: ScheduleTrigger::Weekly,
        day_of_week: Some(DayOfWeek::Saturday),
        time: Some(TimeSpan::from_hms(6, 0, 0)),
        ..Schedule::default()
    }]);
    let collection = SmartListDto::Collection(collection);

    let json = to_stj_string(&collection).expect("writes");
    let read =
        SmartListDto::from_json_value(serde_json::from_str(&json).expect("json")).expect("reads");

    assert!(json.contains("\"Type\": \"Collection\""), "{json}");
    assert_eq!(to_stj_string(&read).expect("writes"), json);
    let SmartListDto::Collection(read) = read else {
        panic!("a collection");
    };
    assert_eq!(
        read.common.schedules.expect("schedules")[0].day_of_week,
        Some(DayOfWeek::Saturday)
    );
}

#[test]
fn playlist_round_trips_as_the_abstract_type() {
    let mut playlist = SmartPlaylistDto::new("Mix");
    playlist.common.id = Some(uuid::Uuid::new_v4().to_string());
    playlist.common.set_media_types(["Audio"]);
    playlist.all_users = true;
    playlist.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: uuid::Uuid::new_v4().simple().to_string(),
        jellyfin_playlist_id: Some("abc".to_owned()),
    }]);
    let playlist = SmartListDto::Playlist(playlist);

    let json = to_stj_string(&playlist).expect("writes");
    let read =
        SmartListDto::from_json_value(serde_json::from_str(&json).expect("json")).expect("reads");

    assert_eq!(to_stj_string(&read).expect("writes"), json);
    let SmartListDto::Playlist(read) = read else {
        panic!("a playlist");
    };
    let mappings = read.user_playlists.expect("mappings");
    assert_eq!(mappings.len(), 1);
    assert_eq!(mappings[0].jellyfin_playlist_id.as_deref(), Some("abc"));
}

// ---- Legacy fields --------------------------------------------------------------------------

#[rstest]
#[case(true, None, Some(1))]
#[case(false, None, None)]
#[case(true, Some(5), Some(5))]
#[case(false, Some(3), Some(3))]
fn hide_when_empty_becomes_min_items_without_overriding_an_explicit_value(
    #[case] hide_when_empty: bool,
    #[case] min_items: Option<i32>,
    #[case] expected: Option<i32>,
) {
    let mut list = SmartPlaylistDto::new("x");
    list.common.hide_when_empty = Some(hide_when_empty);
    list.common.min_items = min_items;

    list.common.migrate_legacy_fields();

    assert_eq!(list.common.min_items, expected);
    assert_eq!(list.common.hide_when_empty, None);
}

#[test]
fn is_played_rules_become_playback_status_rules_in_every_group() {
    let mut list = SmartCollectionDto::new("x");
    list.common.expression_sets = Some(vec![
        ExpressionSet::of(vec![
            Expression::new("IsPlayed", "Equal", "true"),
            Expression::new("Name", "Contains", "true"),
        ]),
        ExpressionSet::of(vec![Expression::new("IsPlayed", "NotEqual", "false")]),
        ExpressionSet {
            expressions: None,
            max_items: None,
        },
    ]);

    list.common.migrate_legacy_fields();

    let rules: Vec<(&str, &str, &str)> = list
        .common
        .expression_sets
        .iter()
        .flatten()
        .flat_map(|s| s.expressions.iter().flatten())
        .map(|e| {
            (
                e.member(),
                e.operator.as_deref().unwrap_or_default(),
                e.target_value.as_deref().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        rules,
        [
            ("PlaybackStatus", "Equal", "Played"),
            ("Name", "Contains", "true"),
            ("PlaybackStatus", "NotEqual", "Unplayed"),
        ]
    );
}

#[test]
fn migration_with_nothing_legacy_changes_nothing() {
    let mut list = SmartPlaylistDto::new("x");
    list.common.min_items = Some(2);
    list.common.expression_sets = Some(vec![ExpressionSet::of(vec![Expression::new(
        "PlaybackStatus",
        "Equal",
        "Played",
    )])]);
    let before = to_stj_string(&list).expect("writes");

    list.common.migrate_legacy_fields();

    assert_eq!(to_stj_string(&list).expect("writes"), before);
}

// ---- Ferrofin's own: the file as System.Text.Json writes it ----------------------------------

/// A new playlist's file, member for member as upstream writes one: the
/// members without `WhenWritingNull` are there as `null`, the others left out.
#[test]
fn a_new_playlist_is_written_as_upstream_writes_it() {
    let mut list = SmartPlaylistDto::new("Rock & Roll <Live>");
    list.common.id = Some("3fa85f64-5717-4562-b3fc-2c963f66afa6".to_owned());
    list.common.set_media_types(["Audio"]);
    list.common.expression_sets = Some(vec![ExpressionSet::of(vec![Expression::new(
        "Genres", "Contains", "Rock",
    )])]);

    let json = to_stj_string(&list).expect("writes");
    let value: serde_json::Value = serde_json::from_str(&json).expect("json");
    let keys: Vec<&str> = value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = vec![
        "Type",
        "Id",
        "Name",
        "ExpressionSets",
        "MediaTypes",
        "IncludeExtras",
        "MatchByMembers",
        "MatchAlternateVersions",
        "GroupIntoCollections",
        "MinItems",
        "Enabled",
        "MaxItems",
        "MaxPlayTimeMinutes",
        "AutoRefresh",
        "Schedules",
        "VisibilitySchedules",
        "SimilarityComparisonFields",
        "Public",
        "AllUsers",
    ];
    let mut keys_sorted = keys.clone();
    keys_sorted.sort_unstable();
    expected.sort_unstable();
    assert_eq!(keys_sorted, expected);
    assert!(json.contains("\"MinItems\": null"), "{json}");
    assert!(
        json.contains(r#""Name": "Rock \u0026 Roll \u003CLive\u003E""#),
        "escaped as System.Text.Json escapes: {json}"
    );
    assert!(
        json.contains(
            "      \"Expressions\": [\n        {\n          \"MemberName\": \"Genres\",\n          \"Operator\": \"Contains\",\n          \"TargetValue\": \"Rock\"\n        }\n      ],\n      \"MaxItems\": null"
        ),
        "{json}"
    );
}

#[test]
fn a_collection_writes_its_unset_collection_id_as_null() {
    let json = to_stj_string(&SmartCollectionDto::new("x")).expect("writes");
    assert!(json.contains("\"JellyfinCollectionId\": null"), "{json}");
    assert!(json.contains("\"Type\": \"Collection\""), "{json}");
}

#[rstest]
#[case("a\"b", r#""a\u0022b""#)]
#[case("a\\b", r#""a\\b""#)]
#[case("tab\tnew\nline\r", r#""tab\tnew\nline\r""#)]
#[case("\u{1}", r#""\u0001""#)]
#[case("\u{7f}", r#""\u007F""#)]
#[case("'+`", r#""\u0027\u002B\u0060""#)]
#[case("Café", r#""Caf\u00E9""#)]
#[case("🎵", r#""\uD83C\uDFB5""#)]
#[case("plain/ascii-_.~", r#""plain/ascii-_.~""#)]
fn strings_are_escaped_as_system_text_json_does(#[case] text: &str, #[case] expected: &str) {
    assert_eq!(to_stj_string(text).expect("writes"), expected);
    // And read back as the same text.
    assert_eq!(
        serde_json::from_str::<String>(expected).expect("reads"),
        text
    );
}

#[test]
fn a_users_rule_writes_the_computed_members() {
    let mut rule = Expression::new("PlaybackStatus", "Equal", "Played");
    rule.user_id = Some("d7fb16f13aea4aa79942dcc7cf22c655".to_owned());
    let json = to_stj_string(&rule).expect("writes");
    assert!(json.contains("\"IsUserSpecific\": true"), "{json}");
    assert!(
        json.contains("\"UserSpecificField\": \"GetPlaybackStatusByUser\""),
        "{json}"
    );
    // Read-only on the way back: they do not stick to the rule.
    let read: Expression = serde_json::from_str(&json).expect("reads");
    assert_eq!(read, rule);

    let plain = to_stj_string(&Expression::new("Name", "Equal", "x")).expect("writes");
    assert!(!plain.contains("IsUserSpecific"), "{plain}");
    assert!(!plain.contains("UserSpecificField"), "{plain}");
}

#[test]
fn a_rule_missing_its_constructor_members_reads_them_as_null() {
    let rule: Expression = serde_json::from_str(r#"{ "MemberName": "Name" }"#).expect("reads");
    assert_eq!(rule.operator, None);
    assert!(
        to_stj_string(&rule)
            .expect("writes")
            .contains("\"TargetValue\": null")
    );
}

#[test]
fn media_types_keep_known_names_once_each() {
    let list: SmartPlaylistDto = serde_json::from_str(
        r#"{ "Name": "x", "MediaTypes": ["Movie", "Nonsense", null, "Movie", "Episode"] }"#,
    )
    .expect("reads");
    assert_eq!(list.common.media_types, ["Movie", "Episode"]);
    let null: SmartPlaylistDto =
        serde_json::from_str(r#"{ "Name": "x", "MediaTypes": null }"#).expect("reads");
    assert_eq!(null.common.media_types, Vec::<String>::new());
}

#[test]
fn member_names_are_matched_case_sensitively_on_disk() {
    let list: SmartPlaylistDto =
        serde_json::from_str(r#"{ "Name": "x", "enabled": false, "public": true }"#)
            .expect("reads");
    assert!(list.common.enabled, "`enabled` is not `Enabled`");
    assert!(!list.public);
}

#[test]
fn a_missing_name_is_refused() {
    assert!(serde_json::from_str::<SmartPlaylistDto>(r#"{ "Type": "Playlist" }"#).is_err());
}

#[rstest]
#[case(r#"{ "Name": "x", "MaxItems": 1.0 }"#)]
#[case(r#"{ "Name": "x", "MaxItems": "5" }"#)]
#[case(r#"{ "Name": "x", "Enabled": null }"#)]
#[case(r#"{ "Name": "x", "AutoRefresh": "Sometimes" }"#)]
fn numbers_and_flags_are_read_strictly(#[case] json: &str) {
    assert!(
        serde_json::from_str::<SmartPlaylistDto>(json).is_err(),
        "{json}"
    );
}

#[rstest]
#[case("\"OnAllChanges\"", AutoRefreshMode::OnAllChanges)]
#[case("\"onlibrarychanges\"", AutoRefreshMode::OnLibraryChanges)]
#[case("2", AutoRefreshMode::OnAllChanges)]
#[case("\"1\"", AutoRefreshMode::OnLibraryChanges)]
fn enums_read_names_in_any_case_and_numbers(#[case] json: &str, #[case] expected: AutoRefreshMode) {
    let list: SmartPlaylistDto =
        serde_json::from_str(&format!(r#"{{ "Name": "x", "AutoRefresh": {json} }}"#))
            .expect("reads");
    assert_eq!(list.common.auto_refresh, expected);
}

#[rstest]
#[case("00:00:00", 0)]
#[case("06:00:00", 6 * 3600 * 10_000_000)]
#[case("1.02:03:04", ((26 * 60 + 3) * 60 + 4) * 10_000_000)]
#[case("00:00:00.5", 5_000_000)]
#[case("00:00:00.0000001", 1)]
#[case("-00:15:00", -15 * 60 * 10_000_000)]
fn time_spans_read_the_constant_format(#[case] text: &str, #[case] ticks: i64) {
    assert_eq!(TimeSpan::parse(text), Some(TimeSpan(ticks)));
}

#[rstest]
#[case("24:00:00")]
#[case("00:60:00")]
#[case("00:15")]
#[case("PT15M")]
#[case("00:00:00.12345678")]
#[case("")]
fn time_spans_refuse_anything_else(#[case] text: &str) {
    assert_eq!(TimeSpan::parse(text), None, "{text}");
}

#[rstest]
#[case(TimeSpan::from_minutes(15), "00:15:00")]
#[case(TimeSpan(((26 * 60 + 3) * 60 + 4) * 10_000_000), "1.02:03:04")]
#[case(TimeSpan(5_000_000), "00:00:00.5000000")]
#[case(TimeSpan(-15 * 60 * 10_000_000), "-00:15:00")]
fn time_spans_write_the_constant_format(#[case] span: TimeSpan, #[case] text: &str) {
    assert_eq!(span.to_string(), text);
}

#[test]
fn date_times_are_written_back_as_read() {
    for text in [
        "2026-12-26T10:15:30.1234567Z",
        "2026-12-26T10:15:30",
        "2026-12-26T10:15:30.12+01:00",
        "2026-12-26",
    ] {
        let read: JsonDateTime =
            serde_json::from_value(serde_json::Value::String(text.to_owned())).expect(text);
        assert_eq!(read.as_str(), text);
        assert!(read.to_utc().is_some(), "{text}");
    }
    assert!(serde_json::from_str::<JsonDateTime>("\"yesterday\"").is_err());
}

#[test]
fn a_utc_date_time_is_written_as_system_text_json_writes_it() {
    use chrono::TimeZone;
    let when = chrono::Utc
        .with_ymd_and_hms(2026, 12, 26, 10, 15, 30)
        .single()
        .expect("date");
    assert_eq!(
        JsonDateTime::from_utc(when).as_str(),
        "2026-12-26T10:15:30Z"
    );
    let fraction = when + chrono::Duration::nanoseconds(123_400_000);
    assert_eq!(
        JsonDateTime::from_utc(fraction).as_str(),
        "2026-12-26T10:15:30.1234Z"
    );
}

#[test]
fn a_whole_runtime_is_written_without_a_fraction() {
    let mut list = SmartPlaylistDto::new("x");
    list.common.total_runtime_minutes = Some(90.0);
    assert!(
        to_stj_string(&list)
            .expect("writes")
            .contains("\"TotalRuntimeMinutes\": 90,")
    );
    list.common.total_runtime_minutes = Some(90.5);
    assert!(
        to_stj_string(&list)
            .expect("writes")
            .contains("\"TotalRuntimeMinutes\": 90.5,")
    );
}

#[test]
fn response_only_members_are_never_read() {
    let list: SmartPlaylistDto = serde_json::from_str(
        r#"{ "Name": "x", "JellyfinSortName": "x", "JellyfinName": "x [Smart]" }"#,
    )
    .expect("reads");
    assert_eq!(list.common.jellyfin_sort_name, None);
    assert_eq!(list.common.jellyfin_name, None);
}

#[test]
fn the_effective_parent_flags_fold_in_the_legacy_ones() {
    let mut rule = Expression::new("Tags", "Contains", "x");
    assert!(!rule.include_parent_tags_effective());
    rule.include_parent_album_tags = Some(true);
    assert!(rule.include_parent_tags_effective());
    rule = Expression::new("Studios", "Contains", "x");
    rule.include_parent_series_studios = Some(true);
    assert!(rule.include_parent_studios_effective());
    rule = Expression::new("Genres", "Contains", "x");
    rule.include_parent_genres = Some(false);
    assert!(!rule.include_parent_genres_effective());
    rule.include_parent_series_genres = Some(true);
    assert!(rule.include_parent_genres_effective());
    assert!(Expression::is_user_specific_field("LastPlayedDate"));
    assert!(!Expression::is_user_specific_field("Name"));
}

#[test]
fn random_group_selection_supports_its_fields_in_any_case() {
    assert!(RandomGroupSelectionDto::is_supported_group_by_field(Some(
        "seriesname"
    )));
    assert!(!RandomGroupSelectionDto::is_supported_group_by_field(Some(
        "Year"
    )));
    assert!(!RandomGroupSelectionDto::is_supported_group_by_field(Some(
        " "
    )));
    assert!(!RandomGroupSelectionDto::is_supported_group_by_field(None));
}

#[test]
fn bumpers_default_as_upstream_initializes_them() {
    let read: BumperConfigDto = serde_json::from_str("{}").expect("reads");
    assert_eq!(read, BumperConfigDto::default());
    assert_eq!(read.break_size, 1);
    assert_eq!(read.bumper_order, "Random");
}
