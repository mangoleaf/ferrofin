// SPDX-License-Identifier: AGPL-3.0-only
//
// Transliterated from jellyfin-smartlists-plugin v12.3.1.0
// (`Jellyfin.Plugin.SmartLists.Tests/Core/QueryEngine/FieldRegistryInvariantTests.cs`, the
// `FieldRequirements` cases of `Core/ExternalListScopeTests.cs` and
// `Core/AlbumOnlyGenresTests.cs`), Copyright (c) jyourstone and the SmartLists contributors,
// AGPL-3.0. Upstream reflects over `Operand`; here the engine's member tables
// (`engine::member`, `engine::user_member`) are what a rule resolves against.

use std::collections::{HashMap, HashSet};

use rstest::rstest;

use super::*;
use crate::smart_lists::engine::{self, Member, UserMember};

/// Every `ExtractionGroup` flag, `None` first.
const GROUPS: [ExtractionGroup; 23] = [
    ExtractionGroup::NONE,
    ExtractionGroup::AUDIO_LANGUAGES,
    ExtractionGroup::AUDIO_QUALITY,
    ExtractionGroup::VIDEO_QUALITY,
    ExtractionGroup::PEOPLE,
    ExtractionGroup::COLLECTIONS,
    ExtractionGroup::PLAYLISTS,
    ExtractionGroup::NEXT_UNWATCHED,
    ExtractionGroup::SERIES_NAME,
    ExtractionGroup::PARENT_TAGS,
    ExtractionGroup::PARENT_STUDIOS,
    ExtractionGroup::PARENT_GENRES,
    ExtractionGroup::SIMILAR_TO,
    ExtractionGroup::LAST_EPISODE_AIR_DATE,
    ExtractionGroup::FILE_INFO,
    ExtractionGroup::LIBRARY_INFO,
    ExtractionGroup::AUDIO_METADATA,
    ExtractionGroup::TEXT_CONTENT,
    ExtractionGroup::ITEM_LISTS,
    ExtractionGroup::USER_DATA,
    ExtractionGroup::DATES,
    ExtractionGroup::EXTERNAL_LISTS,
    ExtractionGroup::PARENT_FAVORITE,
];

/// What the engine reads for a field: the per-user accessor's type or the
/// member's, as one of the CLR type names upstream's check compares.
fn engine_facing_type(field: &FieldMetadata) -> Option<&'static str> {
    if field.is_user_specific {
        return engine::user_member(field.name).map(|m| match m {
            UserMember::Text(_) => "string",
            UserMember::Int(_) => "int",
            UserMember::Double(_) => "double",
            UserMember::Bool(_) => "bool",
        });
    }
    engine::member(field.name).map(|m| match m {
        Member::Text(_) => "string",
        Member::List(_) => "list",
        Member::Bool(_) => "bool",
        Member::Int(_) => "int",
        Member::Float(_) => "float",
        Member::Double(_) => "double",
        Member::NullableInt(_) => "int?",
        Member::NullableFloat(_) => "float?",
        Member::Dictionary => "dictionary",
    })
}

fn clr_type_satisfies(field_type: FieldType, clr: &str) -> bool {
    match field_type {
        FieldType::Text
        | FieldType::Simple
        | FieldType::UserData
        | FieldType::Resolution
        | FieldType::AspectRatio => clr == "string",
        FieldType::Framerate => clr == "float?",
        FieldType::Boolean => clr == "bool",
        FieldType::Date => clr == "double",
        FieldType::Numeric => matches!(clr, "int" | "int?" | "float" | "double"),
        FieldType::List => clr == "list",
        FieldType::Similarity => true,
    }
}

#[test]
fn every_registered_field_has_a_matching_member_on_operand() {
    assert!(FIELDS.len() > 50, "only {} fields", FIELDS.len());
    assert!(engine::member("Genres").is_some());
    assert!(engine::member("DefinitelyNotAnOperandProperty").is_none());
    assert!(engine::user_member("IsFavorite").is_some());
    assert!(engine::user_member("DefinitelyNotAField").is_none());
    let mut problems = Vec::new();
    let mut verified = 0;
    for field in FIELDS {
        if field.field_type == FieldType::Similarity {
            assert!(is_similarity_field(field.name), "{}", field.name);
            continue;
        }
        if engine_facing_type(field).is_some() {
            verified += 1;
        } else {
            problems.push(field.name);
        }
    }
    assert!(
        problems.is_empty(),
        "fields with no operand member: {problems:?}"
    );
    assert!(verified > 50, "only {verified} fields resolved");
}

#[test]
fn every_user_specific_field_has_by_user_storage_and_is_known_to_expression() {
    let mut problems = Vec::new();
    for field in FIELDS {
        if field.is_user_specific != Expression::is_user_specific_field(field.name) {
            problems.push(format!(
                "{}: Expression.IsUserSpecificField disagrees",
                field.name
            ));
        }
        if !field.is_user_specific {
            continue;
        }
        if engine::user_member(field.name).is_none() {
            problems.push(format!("{}: no Get{0}ByUser accessor", field.name));
        }
        if !matches!(
            engine::member(&format!("{}ByUser", field.name)),
            Some(Member::Dictionary)
        ) {
            problems.push(format!("{}: no {0}ByUser dictionary", field.name));
        }
        if engine::member(field.name).is_some() {
            problems.push(format!("{}: a plain member of the same name", field.name));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    assert!(FIELDS.iter().any(|f| f.is_user_specific));
}

#[test]
fn every_field_type_agrees_with_its_operand_clr_type() {
    let mut problems = Vec::new();
    let mut checked = HashSet::new();
    for field in FIELDS {
        if field.field_type == FieldType::Similarity {
            continue;
        }
        let Some(clr) = engine_facing_type(field) else {
            continue;
        };
        checked.insert(field.field_type);
        if !clr_type_satisfies(field.field_type, clr) {
            problems.push(format!("{}: {:?} but {clr}", field.name, field.field_type));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    let unexercised: Vec<_> = FIELD_TYPES
        .iter()
        .filter(|t| **t != FieldType::Similarity && !checked.contains(*t))
        .collect();
    assert!(unexercised.is_empty(), "{unexercised:?}");
}

#[test]
fn every_allowed_operator_is_declared_in_the_operator_catalogue() {
    let catalogued: HashSet<&str> = ALL_OPERATORS.iter().map(|(value, _)| *value).collect();
    let mut problems = Vec::new();
    for field in FIELDS {
        let unknown: Vec<_> = field
            .allowed_operators
            .iter()
            .filter(|op| !catalogued.contains(*op))
            .collect();
        if !unknown.is_empty() {
            problems.push(format!("{}: unknown {unknown:?}", field.name));
        }
        let mut seen = HashSet::new();
        let duplicates: Vec<_> = field
            .allowed_operators
            .iter()
            .filter(|op| !seen.insert(**op))
            .collect();
        if !duplicates.is_empty() {
            problems.push(format!("{}: duplicate {duplicates:?}", field.name));
        }
        if field.allowed_operators.is_empty() {
            problems.push(format!("{}: no allowed operators", field.name));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn get_operators_for_field_mirrors_metadata_and_falls_back_for_unknown_fields() {
    for field in FIELDS {
        assert_eq!(registry_operators(field.name), field.allowed_operators);
    }
    assert_eq!(registry_operators("NoSuchField"), [] as [&str; 0]);
    assert_eq!(
        operators_for_field("NoSuchField"),
        ALL_OPERATORS.iter().map(|(v, _)| *v).collect::<Vec<_>>()
    );
}

type Predicate = (&'static str, FieldType, fn(&str) -> bool);

#[test]
fn type_predicates_classify_exactly_the_fields_with_that_field_type() {
    let predicates: [Predicate; 9] = [
        ("IsDateField", FieldType::Date, is_date_field),
        ("IsListField", FieldType::List, is_list_field),
        ("IsNumericField", FieldType::Numeric, is_numeric_field),
        ("IsBooleanField", FieldType::Boolean, is_boolean_field),
        ("IsSimpleField", FieldType::Simple, is_simple_field),
        (
            "IsResolutionField",
            FieldType::Resolution,
            is_resolution_field,
        ),
        (
            "IsAspectRatioField",
            FieldType::AspectRatio,
            is_aspect_ratio_field,
        ),
        ("IsFramerateField", FieldType::Framerate, is_framerate_field),
        (
            "IsSimilarityField",
            FieldType::Similarity,
            is_similarity_field,
        ),
    ];
    let mut problems = Vec::new();
    for field in FIELDS {
        for (name, field_type, predicate) in predicates {
            if predicate(field.name) != (field.field_type == field_type) {
                problems.push(format!("{name}('{}')", field.name));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn flag_predicates_match_the_people_and_user_specific_metadata_flags() {
    let mut problems = Vec::new();
    for field in FIELDS {
        if is_people_field(field.name) != field.is_people_field {
            problems.push(format!("IsPeopleField('{}')", field.name));
        }
        if is_user_data_field(field.name) != field.is_user_specific {
            problems.push(format!("IsUserDataField('{}')", field.name));
        }
        if field.is_people_field && !field.extraction_group.contains(ExtractionGroup::PEOPLE) {
            problems.push(format!("{}: a people field outside People", field.name));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn is_expensive_field_equals_extraction_group_outside_the_cheap_groups() {
    for field in FIELDS {
        let expected =
            field.extraction_group.without(ExtractionGroup::CHEAP) != ExtractionGroup::NONE;
        assert_eq!(field.is_expensive(), expected, "{}", field.name);
        assert_eq!(is_expensive_field(field.name), expected, "{}", field.name);
    }
}

#[rstest]
#[case("Name", false)] // ExtractionGroup.None - direct BaseItem property
#[case("Overview", false)] // TextContent - cheap
#[case("Genres", false)] // ItemLists - cheap
#[case("Tags", false)] // ItemLists - cheap
#[case("DateCreated", false)] // Dates - cheap
#[case("LibraryName", false)] // LibraryInfo - cheap
#[case("IsFavorite", false)] // UserData - cheap
#[case("Album", false)] // AudioMetadata - cheap
#[case("FolderPath", false)] // FileInfo - cheap
#[case("Actors", true)] // People
#[case("Collections", true)] // Collections
#[case("Playlists", true)] // Playlists
#[case("Resolution", true)] // VideoQuality
#[case("AudioLanguages", true)] // AudioLanguages
#[case("AudioCodec", true)] // AudioQuality
#[case("SeriesName", true)] // SeriesName
#[case("NextUnwatched", true)] // NextUnwatched
#[case("LastEpisodeAirDate", true)] // LastEpisodeAirDate
#[case("ExternalList", true)] // ExternalLists
#[case("SimilarTo", true)] // SimilarTo
fn is_expensive_field_pins_the_known_tier_of_each_extraction_group(
    #[case] field: &str,
    #[case] expected: bool,
) {
    assert!(get_field(field).is_some());
    assert_eq!(is_expensive_field(field), expected);
}

#[rstest]
#[case("NoSuchField")]
#[case("")]
#[case("Name; DROP TABLE")]
fn all_predicates_return_false_for_an_unregistered_field_name(#[case] field: &str) {
    assert!(!is_date_field(field));
    assert!(!is_list_field(field));
    assert!(!is_people_field(field));
    assert!(!is_numeric_field(field));
    assert!(!is_boolean_field(field));
    assert!(!is_expensive_field(field));
    assert!(!is_user_data_field(field));
    assert!(!is_simple_field(field));
    assert!(!is_resolution_field(field));
    assert!(!is_framerate_field(field));
    assert!(!is_similarity_field(field));
}

#[test]
fn field_names_are_case_insensitively_unique_and_round_trip_through_get_field() {
    let mut seen = HashMap::new();
    for name in all_field_names() {
        let key = ferrofin_util::string_extensions::ordinal_ignore_case_key(name);
        assert!(seen.insert(key, name).is_none(), "{name} collides");
        let field = get_field(name).expect("registered");
        assert_eq!(field.name, name);
        assert!(
            !field.display_label.trim().is_empty(),
            "{name} has no label"
        );
    }
}

#[test]
fn get_field_is_case_insensitive_and_returns_none_for_unknown_names() {
    assert_eq!(
        get_field("productionyear").map(|f| f.name),
        Some("ProductionYear")
    );
    assert!(get_field("PRODUCTIONYEAR").is_some());
    assert!(get_field("NoSuchField").is_none());
    assert!(get_field("").is_none());
    assert_eq!(extraction_group("NoSuchField"), ExtractionGroup::NONE);
}

#[test]
fn every_field_appears_in_exactly_one_category_bucket() {
    let mut seen: HashMap<&str, Vec<FieldCategory>> = HashMap::new();
    for category in FIELD_CATEGORIES {
        for field in fields_by_category(category) {
            assert_eq!(field.category, category);
            seen.entry(field.name).or_default().push(category);
        }
    }
    for field in FIELDS {
        assert_eq!(
            seen.get(field.name).map(Vec::len),
            Some(1),
            "{}",
            field.name
        );
    }
    assert_eq!(seen.len(), FIELDS.len());
}

#[test]
fn extraction_group_membership_matches_each_fields_declared_flags() {
    for group in GROUPS {
        let actual: HashSet<&str> = fields_in_extraction_group(group).into_iter().collect();
        if group == ExtractionGroup::NONE {
            assert!(actual.is_empty());
            continue;
        }
        let expected: HashSet<&str> = FIELDS
            .iter()
            .filter(|f| f.extraction_group.contains(group))
            .map(|f| f.name)
            .collect();
        assert_eq!(actual, expected, "{group:?}");
    }
    for field in FIELDS {
        assert_eq!(
            extraction_group(field.name),
            field.extraction_group,
            "{}",
            field.name
        );
    }
}

#[test]
fn category_and_group_accessors_return_the_same_contents_per_call() {
    let names =
        |fields: Vec<&FieldMetadata>| fields.into_iter().map(|f| f.name).collect::<Vec<_>>();
    assert_eq!(
        names(fields_by_category(FieldCategory::Video)),
        names(fields_by_category(FieldCategory::Video))
    );
    assert_eq!(
        fields_in_extraction_group(ExtractionGroup::PEOPLE),
        fields_in_extraction_group(ExtractionGroup::PEOPLE)
    );
}

// ----- Ferrofin's own -----

#[test]
fn version_fields_are_registered_and_in_the_version_groups() {
    for name in VERSION_FIELDS {
        let field = get_field(name).expect("registered");
        let group = field.extraction_group;
        assert!(
            group == ExtractionGroup::NONE || VERSION_EXTRACTION_GROUPS.contains(group),
            "{name}"
        );
    }
}

#[rstest]
#[case("480p", 480)]
#[case("4K", 2160)]
#[case("8K", 4320)]
#[case("4k", -1)]
#[case("", -1)]
fn height_for_resolution_is_exact_case(#[case] value: &str, #[case] height: i32) {
    assert_eq!(height_for_resolution(value), height);
}

#[test]
fn available_fields_for_api_keeps_upstreams_shape() {
    let document = available_fields_for_api();
    let content = document["ContentFields"].as_array().expect("content");
    assert!(content.iter().all(|f| f["Value"] != "ItemType"));
    assert_eq!(content[0], json!({ "Value": "Name", "Label": "Name" }));
    assert_eq!(
        document["PeopleFields"],
        json!([{ "Value": "People", "Label": "People" }])
    );
    let versions: Vec<&str> = document["VersionFields"]
        .as_array()
        .expect("versions")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut sorted = versions.clone();
    sorted.sort_unstable();
    assert_eq!(versions, sorted);
    assert_eq!(document["Operators"].as_array().map(Vec::len), Some(16));
    assert_eq!(document["OrderOptions"].as_array().map(Vec::len), Some(24));
    assert_eq!(
        document["FieldOperators"]["Is3D"],
        json!(["Equal", "NotEqual"])
    );
    assert_eq!(
        document["SimilarityComparisonFields"][3],
        json!({ "Value": "ActorRoles", "Label": "Actor Roles (Character Names)" })
    );
}

// ----- FieldRequirements -----

fn analyze(rules: Vec<Expression>) -> FieldRequirements {
    FieldRequirements::analyze(&[ExpressionSet::of(rules)], None, None)
}

#[test]
fn included_external_list_urls_are_the_raw_equal_rule_urls() {
    let requirements = FieldRequirements::analyze(
        &[
            ExpressionSet::of(vec![Expression::new(
                "ExternalList",
                "Equal",
                " https://mdblist.com/lists/a/b ",
            )]),
            ExpressionSet::of(vec![
                Expression::new("ExternalList", "NotEqual", "https://mdblist.com/lists/a/c"),
                Expression::new("ExternalList", "Equal", ""),
            ]),
        ],
        None,
        None,
    );
    assert_eq!(
        requirements.external_list_urls,
        [
            " https://mdblist.com/lists/a/b ",
            "https://mdblist.com/lists/a/c"
        ]
    );
    assert_eq!(
        requirements.included_external_list_urls,
        [" https://mdblist.com/lists/a/b "]
    );
}

#[test]
fn only_album_genres_wants_the_ancestor_walk_on_genres_only() {
    let wants_walk = |rule: Expression| {
        analyze(vec![rule])
            .required_groups
            .contains(ExtractionGroup::PARENT_GENRES)
    };
    assert!(!wants_walk(Expression::new("Genres", "Equal", "Jazz")));
    assert!(wants_walk(Expression {
        only_album_genres: Some(true),
        ..Expression::new("Genres", "Equal", "Jazz")
    }));
    assert!(!wants_walk(Expression {
        only_album_genres: Some(true),
        ..Expression::new("Tags", "Equal", "Jazz")
    }));
}

#[test]
fn analyze_collects_groups_users_and_options() {
    let requirements = FieldRequirements::analyze(
        &[ExpressionSet::of(vec![
            Expression::new("Actors", "Contains", "x"),
            Expression {
                include_parent_tags: Some(true),
                ..Expression::new("Tags", "Equal", "a")
            },
            Expression {
                user_id: Some("3fa85f64-5717-4562-b3fc-2c963f66afa6".to_owned()),
                ..Expression::new("IsFavorite", "Equal", "true")
            },
            Expression {
                user_id: Some("3FA85F6457174562B3FC2C963F66AFA6".to_owned()),
                include_parent_favorite: Some(true),
                ..Expression::new("IsFavorite", "Equal", "true")
            },
            Expression {
                user_id: Some("not-a-guid".to_owned()),
                ..Expression::new("PlayCount", "Equal", "1")
            },
            Expression {
                include_unwatched_series: Some(false),
                ..Expression::new("NextUnwatched", "Equal", "true")
            },
            Expression::new("SimilarTo", "Equal", "Alien"),
        ])],
        Some(&["SeriesName Ascending", "Runtime Descending"]),
        Some(&RandomGroupSelectionDto {
            enabled: true,
            group_by: Some("Genres".to_owned()),
            minimum_items: None,
        }),
    );
    let groups = requirements.required_groups;
    for group in [
        ExtractionGroup::PEOPLE,
        ExtractionGroup::ITEM_LISTS,
        ExtractionGroup::PARENT_TAGS,
        ExtractionGroup::USER_DATA,
        ExtractionGroup::PARENT_FAVORITE,
        ExtractionGroup::NEXT_UNWATCHED,
        ExtractionGroup::SIMILAR_TO,
        ExtractionGroup::SERIES_NAME,
        ExtractionGroup::TEXT_CONTENT,
    ] {
        assert!(groups.contains(group), "{group:?}");
    }
    assert!(!groups.contains(ExtractionGroup::AUDIO_METADATA));
    assert_eq!(
        requirements.additional_user_ids,
        ["3fa85f6457174562b3fc2c963f66afa6"]
    );
    assert!(!requirements.include_unwatched_series);
    assert_eq!(requirements.similar_to_expressions.len(), 1);
    assert_eq!(requirements.collection_recursion_depth, 1);
}

#[test]
fn analyze_of_nothing_is_the_default() {
    assert_eq!(
        FieldRequirements::analyze(&[], None, None),
        FieldRequirements::default()
    );
    let disabled = RandomGroupSelectionDto {
        enabled: false,
        group_by: Some("Genres".to_owned()),
        minimum_items: None,
    };
    assert_eq!(
        FieldRequirements::analyze(&[], None, Some(&disabled)).required_groups,
        ExtractionGroup::NONE
    );
}
