// SPDX-License-Identifier: AGPL-3.0-only
//
// Transliterated from jellyfin-smartlists-plugin's tests, Copyright (c) jyourstone and the
// SmartLists contributors, AGPL-3.0: `Services/Shared/SmartListFileSystemMigrationTests.cs`
// (v12.3.1.0), and `Services/Shared/StorageMigrationHostedServiceTests.cs` and the on-disk cases
// of `Core/SavedListJsonTests.cs` (first shipped in v12.4.0.4-rc, over code unchanged from the
// v12.3.1.0 pin). The C# expected values are the oracle; the cases after them are Ferrofin's.

use std::path::PathBuf;

use super::super::model::{Expression, ExpressionSet};
use super::*;

/// A temp data folder, as upstream's `TempDataFolder`.
struct TempDataFolder(tempfile::TempDir);

impl TempDataFolder {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("tempdir"))
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn path_of(&self, relative: &str) -> PathBuf {
        self.0.path().join(relative)
    }

    fn write(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.path_of(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, content).expect("write");
        path
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path_of(relative)).expect(relative)
    }

    /// Every file, relative and `/`-separated, sorted.
    fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).expect("read_dir").filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, root, out);
                } else {
                    let relative = path.strip_prefix(root).expect("relative");
                    out.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut out = Vec::new();
        walk(self.path(), self.path(), &mut out);
        out.sort();
        out
    }
}

fn config(name: &str) -> String {
    format!(r#"{{ "Type": "Playlist", "Name": "{name}" }}"#)
}

const MARKER: &str = "smartlists/.migration_v2_complete";

fn group(rules: Vec<Expression>) -> ExpressionSet {
    ExpressionSet::of(rules)
}

fn include_only_collections_rule(op: &str, value: &str) -> Expression {
    let mut rule = Expression::new("Collections", op, value);
    rule.include_collection_only = Some(true);
    rule
}

fn include_only_playlists_rule(op: &str, value: &str) -> Expression {
    let mut rule = Expression::new("Playlists", op, value);
    rule.include_playlist_only = Some(true);
    rule
}

fn rules(sets: Option<&Vec<ExpressionSet>>) -> Vec<&Expression> {
    sets.into_iter()
        .flatten()
        .flat_map(|s| s.expressions.iter().flatten())
        .collect()
}

// ---- StorageMigrationHostedServiceTests -------------------------------------------------------

#[test]
fn flat_config_files_move_into_their_list_folder() {
    let data = TempDataFolder::new();
    let a = Uuid::new_v4().to_string();
    let b = Uuid::new_v4().to_string();
    data.write(&format!("smartlists/{a}.json"), &config("A"));
    data.write(&format!("smartlists/{b}.json"), &config("B"));
    data.write("smartlists/settings.json", "not a list");

    migrate_storage(data.path());

    assert_eq!(
        data.read(&format!("smartlists/{a}/config.json")),
        config("A")
    );
    assert_eq!(
        data.read(&format!("smartlists/{b}/config.json")),
        config("B")
    );
    let mut expected = vec![
        MARKER.to_owned(),
        format!("smartlists/{a}/config.json"),
        format!("smartlists/{b}/config.json"),
        "smartlists/settings.json".to_owned(),
    ];
    expected.sort();
    assert_eq!(data.files(), expected);
    assert!(data.read(MARKER).starts_with("Migration completed at "));
}

/// The smartplaylists/ folder of the oldest versions is emptied, and removed
/// once only clutter is left.
#[test]
fn legacy_smart_playlists_folder_is_migrated_and_removed() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(&format!("smartplaylists/{id}.json"), &config("Legacy"));
    data.write("smartplaylists/.DS_Store", "");

    migrate_storage(data.path());

    assert_eq!(
        data.read(&format!("smartlists/{id}/config.json")),
        config("Legacy")
    );
    assert!(!data.path_of("smartplaylists").exists());
}

#[test]
fn legacy_smart_playlists_folder_with_other_files_is_kept() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(&format!("smartplaylists/{id}.json"), &config("Legacy"));
    data.write("smartplaylists/readme.txt", "the user's own file");

    migrate_storage(data.path());

    let left: Vec<String> = data
        .files()
        .into_iter()
        .filter(|f| f.starts_with("smartplaylists/"))
        .collect();
    assert_eq!(left, ["smartplaylists/readme.txt"]);
}

#[test]
fn legacy_image_folders_move_into_the_list_folder() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(
        &format!("smartlists/{id}/config.json"),
        &config("Has images"),
    );
    data.write(&format!("smartlists/images/{id}/primary.png"), "primary");
    data.write(&format!("smartlists/images/{id}/backdrop.jpg"), "backdrop");

    migrate_storage(data.path());

    assert_eq!(
        data.read(&format!("smartlists/{id}/primary.png")),
        "primary"
    );
    assert_eq!(
        data.read(&format!("smartlists/{id}/backdrop.jpg")),
        "backdrop"
    );
    assert!(!data.path_of("smartlists/images").exists());
}

#[test]
fn legacy_images_folder_with_a_folder_that_is_not_a_list_is_left_alone() {
    let data = TempDataFolder::new();
    data.write("smartlists/images/thumbnails/primary.png", "not a list's");

    migrate_storage(data.path());

    assert_eq!(
        data.read("smartlists/images/thumbnails/primary.png"),
        "not a list's"
    );
}

/// When a list already has its new-layout copy, that copy wins: the old file
/// is dropped rather than written over it, for configs and images alike.
#[test]
fn already_migrated_list_keeps_its_new_copy_and_drops_the_old_one() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(&format!("smartlists/{id}/config.json"), &config("Current"));
    data.write(&format!("smartlists/{id}/primary.png"), "current image");
    data.write(&format!("smartlists/{id}.json"), &config("Stale flat copy"));
    data.write(
        &format!("smartplaylists/{id}.json"),
        &config("Stale legacy copy"),
    );
    data.write(
        &format!("smartlists/images/{id}/primary.png"),
        "stale image",
    );

    migrate_storage(data.path());

    let mut expected = vec![
        MARKER.to_owned(),
        format!("smartlists/{id}/config.json"),
        format!("smartlists/{id}/primary.png"),
    ];
    expected.sort();
    assert_eq!(data.files(), expected);
    assert_eq!(
        data.read(&format!("smartlists/{id}/config.json")),
        config("Current")
    );
    assert_eq!(
        data.read(&format!("smartlists/{id}/primary.png")),
        "current image"
    );
}

/// The marker makes it one-shot: once written, files in an old layout are no
/// longer touched.
#[test]
fn marker_makes_later_starts_do_nothing() {
    let data = TempDataFolder::new();
    migrate_storage(data.path());
    let flat = data.write(
        &format!("smartlists/{}.json", Uuid::new_v4()),
        &config("After"),
    );

    let report = migrate_storage(data.path());

    assert!(flat.exists());
    assert!(report.already_complete);
}

#[test]
fn second_run_without_the_marker_changes_nothing_more() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(&format!("smartlists/{id}.json"), &config("Once"));
    data.write(&format!("smartlists/images/{id}/logo.png"), "logo");
    migrate_storage(data.path());
    let snapshot = |data: &TempDataFolder| -> Vec<(String, String)> {
        data.files()
            .into_iter()
            .filter(|f| f != MARKER)
            .map(|f| (f.clone(), data.read(&f)))
            .collect()
    };
    let after_first = snapshot(&data);
    fs::remove_file(data.path_of(MARKER)).expect("remove marker");

    migrate_storage(data.path());

    assert_eq!(snapshot(&data), after_first);
}

#[test]
fn no_smart_lists_folder_yet_is_created_with_the_marker() {
    let data = TempDataFolder::new();

    migrate_storage(data.path());

    assert_eq!(data.files(), [MARKER]);
}

/// A list whose folder cannot be created (here a stray file already has the
/// folder's name) is skipped, not lost: its old file stays where the stores
/// still read it, and the other lists are migrated.
#[test]
fn one_list_failing_keeps_its_old_file_and_migrates_the_rest() {
    let data = TempDataFolder::new();
    let blocked = Uuid::new_v4().to_string();
    let fine = Uuid::new_v4().to_string();
    data.write(
        &format!("smartlists/{blocked}"),
        "a stray file where the list folder should go",
    );
    data.write(&format!("smartlists/{blocked}.json"), &config("Blocked"));
    data.write(&format!("smartlists/{fine}.json"), &config("Fine"));

    migrate_storage(data.path());

    assert_eq!(
        data.read(&format!("smartlists/{blocked}.json")),
        config("Blocked")
    );
    assert_eq!(
        data.read(&format!("smartlists/{fine}/config.json")),
        config("Fine")
    );
}

// ---- SmartListFileSystemMigrationTests: collections, pure include-only lists -----------------

#[test]
fn pure_include_only_collection_migrates_to_collection_media_type_and_name_rule() {
    let mut dto = SmartCollectionDto::new("Legacy");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![group(vec![
        include_only_collections_rule("Contains", "Marvel"),
        Expression::new("Studios", "Contains", "Disney"),
    ])]);

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Collection"]);
    let rules = rules(dto.common.expression_sets.as_ref());
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].member(), "Name");
    assert_eq!(rules[0].operator.as_deref(), Some("Contains"));
    assert_eq!(rules[0].target_value.as_deref(), Some("Marvel"));
    assert_eq!(rules[0].include_collection_only, None);
    assert_eq!(rules[0].include_playlist_only, None);
    assert_eq!(rules[1].member(), "Studios");
    assert_eq!(rules[1].operator.as_deref(), Some("Contains"));
    assert_eq!(rules[1].target_value.as_deref(), Some("Disney"));
    assert!(!dto.common.match_by_members);
}

#[test]
fn legacy_collection_json_loads_with_group_into_collections_off() {
    let mut dto: SmartCollectionDto = serde_json::from_str(
        r#"{
          "Name": "Legacy",
          "MediaTypes": ["Movie"],
          "ExpressionSets": [
            { "Expressions": [ { "MemberName": "Genres", "Operator": "Contains", "TargetValue": "Action" } ] }
          ]
        }"#,
    )
    .expect("reads");
    apply_collection_post_processing(&mut dto);

    assert!(!dto.common.group_into_collections);
}

#[test]
fn pure_include_only_playlists_rule_migrates_to_playlist_media_type() {
    let mut dto = SmartCollectionDto::new("Legacy");
    dto.common.set_media_types(["Audio"]);
    dto.common.expression_sets = Some(vec![group(vec![include_only_playlists_rule(
        "Equal",
        "Morning Mix",
    )])]);

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Playlist"]);
    let rules = rules(dto.common.expression_sets.as_ref());
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].member(), "Name");
    assert_eq!(rules[0].operator.as_deref(), Some("Equal"));
    assert_eq!(rules[0].target_value.as_deref(), Some("Morning Mix"));
    assert_eq!(rules[0].include_playlist_only, None);
}

/// Upstream also checks `new SmartList(dto).CollectionSearchDepth == 3`; the
/// depth extraction is ported with the engine (Day 3 of the port), which adds
/// that assertion.
#[test]
fn pure_include_only_collection_keeps_collection_search_depth_reachable() {
    let mut dto = SmartCollectionDto::new("Legacy depth");
    dto.common.id = Some("legacy-depth".to_owned());
    dto.common.set_media_types(["Movie"]);
    let mut rule = include_only_collections_rule("Contains", "Marvel");
    rule.collection_search_depth = Some(3);
    dto.common.expression_sets = Some(vec![group(vec![rule])]);

    apply_collection_post_processing(&mut dto);

    let rules = rules(dto.common.expression_sets.as_ref());
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].member(), "Name");
    assert_eq!(rules[0].collection_search_depth, Some(3));
}

// ---- Collections, mixed legacy lists -------------------------------------------------------------

#[test]
fn mixed_legacy_collection_keeps_item_media_types_and_appends_container_type() {
    let mut dto = SmartCollectionDto::new("Mixed");
    dto.common.set_media_types(["Movie", "Series"]);
    dto.common.expression_sets = Some(vec![
        group(vec![include_only_collections_rule("Contains", "Marvel")]),
        group(vec![Expression::new("Genres", "Contains", "Action")]),
    ]);

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Movie", "Series", "Collection"]);
    let sets = dto.common.expression_sets.as_ref().expect("sets");
    let migrated = sets[0].expressions.as_ref().expect("rules");
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0].member(), "Name");
    assert_eq!(migrated[0].include_collection_only, None);
    let item = sets[1].expressions.as_ref().expect("rules");
    assert_eq!(item.len(), 1);
    assert_eq!(item[0], Expression::new("Genres", "Contains", "Action"));
}

#[test]
fn group_with_both_include_only_flavors_gains_both_container_types() {
    let mut dto = SmartCollectionDto::new("Both Flavors");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![group(vec![
        include_only_collections_rule("Contains", "Marvel"),
        include_only_playlists_rule("Equal", "Morning Mix"),
    ])]);

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Collection", "Playlist"]);
    let rules = rules(dto.common.expression_sets.as_ref());
    assert_eq!(rules.len(), 2);
    assert!(rules.iter().all(|r| r.member() == "Name"));
}

#[test]
fn normal_collections_membership_rule_is_not_rewritten() {
    let mut dto = SmartCollectionDto::new("Membership");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![group(vec![Expression::new(
        "Collections",
        "Contains",
        "Marvel",
    )])]);

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Movie"]);
    let rules = rules(dto.common.expression_sets.as_ref());
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].member(), "Collections");
}

// ---- Playlists: flags are stripped, never migrated -------------------------------------------

#[test]
fn playlist_with_include_only_flags_has_flags_stripped_without_migration() {
    let mut dto = SmartPlaylistDto::new("Legacy Playlist");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![group(vec![
        include_only_collections_rule("Contains", "Marvel"),
        include_only_playlists_rule("Equal", "Morning Mix"),
    ])]);

    apply_playlist_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Movie"]);
    let rules = rules(dto.common.expression_sets.as_ref());
    assert_eq!(rules[0].member(), "Collections");
    assert_eq!(rules[1].member(), "Playlists");
    assert!(
        rules
            .iter()
            .all(|r| r.include_collection_only.is_none() && r.include_playlist_only.is_none())
    );
}

#[test]
fn playlist_include_only_group_is_removed_when_other_groups_remain() {
    let normal = group(vec![Expression::new("Genres", "Contains", "Action")]);
    let mut dto = SmartPlaylistDto::new("Legacy Mixed Playlist");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![
        group(vec![include_only_collections_rule("Contains", "Marvel")]),
        normal.clone(),
    ]);

    apply_playlist_post_processing(&mut dto);

    assert_eq!(dto.common.expression_sets, Some(vec![normal]));
}

#[test]
fn playlist_with_container_media_types_has_them_dropped() {
    let mut dto = SmartPlaylistDto::new("Hand-edited");
    dto.common
        .set_media_types(["Movie", "Collection", "Playlist"]);
    dto.common.expression_sets = Some(vec![group(vec![Expression::new(
        "Genres", "Contains", "Action",
    )])]);

    apply_playlist_post_processing(&mut dto);

    assert_eq!(dto.common.media_types, ["Movie"]);
}

#[test]
fn playlist_with_group_into_collections_has_the_flag_cleared() {
    let mut dto = SmartPlaylistDto::new("Hand-edited");
    dto.common.set_media_types(["Movie"]);
    dto.common.group_into_collections = true;

    apply_playlist_post_processing(&mut dto);

    assert!(!dto.common.group_into_collections);
}

#[test]
fn collection_with_max_play_time_has_the_limit_cleared() {
    let mut dto = SmartCollectionDto::new("Truncated By A Hidden Limit");
    dto.common.set_media_types(["Movie"]);
    dto.common.max_play_time_minutes = Some(120);

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto.common.max_play_time_minutes, None);
}

#[test]
fn converting_a_playlist_to_a_collection_drops_max_play_time() {
    // The other half of the same leak: Convert to Collection would otherwise carry the
    // playlist's Max Playtime onto a list whose form has no way to see or clear it.
    let mut playlist = SmartPlaylistDto::new("Two Hours Of Action");
    playlist.common.set_media_types(["Movie"]);
    playlist.common.max_play_time_minutes = Some(120);
    playlist.common.expression_sets = Some(vec![ExpressionSet::of(vec![Expression::new(
        "Genres", "Contains", "Action",
    )])]);

    let collection = SmartCollectionDto::from_playlist(playlist);

    assert_eq!(collection.common.max_play_time_minutes, None);
}

// ---- Idempotency and already-migrated lists -----------------------------------------------------

#[test]
fn collection_migration_is_idempotent() {
    let mut dto = SmartCollectionDto::new("Mixed");
    dto.common.set_media_types(["Movie"]);
    dto.common.expression_sets = Some(vec![
        group(vec![include_only_collections_rule("Contains", "Marvel")]),
        group(vec![include_only_playlists_rule("Equal", "Morning Mix")]),
        group(vec![Expression::new("Genres", "Contains", "Action")]),
    ]);

    apply_collection_post_processing(&mut dto);
    let after_first = dto.clone();
    apply_collection_post_processing(&mut dto);

    assert_eq!(dto, after_first);
}

#[test]
fn already_migrated_collection_is_left_untouched() {
    let mut dto = SmartCollectionDto::new("New Format");
    dto.common.set_media_types(["Movie", "Collection"]);
    dto.common.match_by_members = true;
    dto.common.expression_sets = Some(vec![group(vec![Expression::new(
        "Name", "Contains", "Marvel",
    )])]);
    let before = dto.clone();

    apply_collection_post_processing(&mut dto);

    assert_eq!(dto, before);
}

// ---- SavedListJsonTests: files on disk -----------------------------------------------------------

/// The oldest files have no Type at all: the store reads them as playlists.
#[test]
fn legacy_file_without_type_loads_as_a_playlist() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(
        &format!("smartlists/{id}/config.json"),
        &format!(r#"{{ "Id": "{id}", "Name": "Old", "MediaTypes": ["Movie"] }}"#),
    );

    let read = SmartListFileSystem::new(data.path())
        .expect("fs")
        .read_all();

    assert_eq!(read.playlists.len(), 1);
    assert_eq!(read.playlists[0].common.id.as_deref(), Some(id.as_str()));
    assert_eq!(read.playlists[0].common.r#type, SmartListType::Playlist);
    assert_eq!(read.collections, Vec::<SmartCollectionDto>::new());
    assert_eq!(read.skipped_files, 0);
}

/// A file an older version wrote, with `HideWhenEmpty` and an `IsPlayed` rule,
/// loads migrated.
#[test]
fn old_file_loads_with_its_legacy_fields_migrated() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(
        &format!("smartlists/{id}/config.json"),
        &format!(
            r#"{{ "Type": "Playlist", "Id": "{id}", "Name": "Unwatched", "MediaTypes": ["Movie"], "HideWhenEmpty": true,
             "ExpressionSets": [ {{ "Expressions": [ {{ "MemberName": "IsPlayed", "Operator": "Equal", "TargetValue": "false" }} ] }} ] }}"#
        ),
    );

    let read = SmartListFileSystem::new(data.path())
        .expect("fs")
        .read_all();

    let playlist = &read.playlists[0];
    assert_eq!(playlist.common.min_items, Some(1));
    assert_eq!(playlist.common.hide_when_empty, None);
    let rules = rules(playlist.common.expression_sets.as_ref());
    assert_eq!(rules.len(), 1);
    assert_eq!(
        (rules[0].member(), rules[0].target_value.as_deref()),
        ("PlaybackStatus", Some("Unplayed"))
    );
}

// ---- Ferrofin's own --------------------------------------------------------------------------

fn store(data: &TempDataFolder) -> SmartListStore {
    SmartListStore::new(SmartListFileSystem::new(data.path()).expect("fs"))
}

#[test]
fn every_layout_is_read_the_newest_copy_winning() {
    let data = TempDataFolder::new();
    let both = Uuid::new_v4().to_string();
    let flat = Uuid::new_v4().to_string();
    let legacy = Uuid::new_v4().to_string();
    data.write(&format!("smartlists/{both}/config.json"), &config("Folder"));
    data.write(&format!("smartlists/{both}.json"), &config("Stale"));
    data.write(&format!("smartlists/{flat}.json"), &config("Flat"));
    data.write(&format!("smartplaylists/{legacy}.json"), &config("Legacy"));
    data.write(
        &format!("smartplaylists/{}.json", both.to_uppercase()),
        &config("Stale too"),
    );
    data.write("smartlists/not-a-list/config.json", &config("Ignored"));

    let read = SmartListFileSystem::new(data.path())
        .expect("fs")
        .read_all();

    let mut names: Vec<&str> = read
        .playlists
        .iter()
        .map(|p| p.common.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Flat", "Folder", "Legacy"]);
    assert_eq!(read.skipped_files, 0);
}

#[rstest::rstest]
#[case(r#""Collection""#, Some(SmartListType::Collection))]
#[case(r#""collection""#, Some(SmartListType::Collection))]
#[case(r#""1""#, Some(SmartListType::Collection))]
#[case("1", Some(SmartListType::Collection))]
#[case("0", Some(SmartListType::Playlist))]
// A number is a playlist unless it is 1, the enum stores any other.
#[case("5", Some(SmartListType::Playlist))]
// `Enum.TryParse` parses it, and it is neither kind: skipped.
#[case(r#""2""#, None)]
// Not a name: the deserializer refuses it.
#[case(r#""Smart""#, None)]
#[case("null", None)]
#[case("true", None)]
#[case("1.5", None)]
fn a_files_type_reads_as_the_plugin_reads_it(
    #[case] type_json: &str,
    #[case] expected: Option<SmartListType>,
) {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4().to_string();
    data.write(
        &format!("smartlists/{id}/config.json"),
        &format!(r#"{{ "Type": {type_json}, "Name": "x", "Id": "{id}" }}"#),
    );

    let read = SmartListFileSystem::new(data.path())
        .expect("fs")
        .read_all();

    let found = match (read.playlists.len(), read.collections.len()) {
        (1, 0) => Some(SmartListType::Playlist),
        (0, 1) => Some(SmartListType::Collection),
        _ => None,
    };
    assert_eq!(found, expected);
    assert_eq!(read.skipped_files, usize::from(expected.is_none()));
}

#[test]
fn a_file_that_is_not_a_list_is_skipped_and_counted() {
    let data = TempDataFolder::new();
    data.write(
        &format!("smartlists/{}/config.json", Uuid::new_v4()),
        "{ not json",
    );
    data.write(
        &format!("smartlists/{}/config.json", Uuid::new_v4()),
        r#"{ "Type": "Playlist" }"#,
    );
    data.write(
        &format!("smartlists/{}/config.json", Uuid::new_v4()),
        &config("Fine"),
    );

    let read = SmartListFileSystem::new(data.path())
        .expect("fs")
        .read_all();

    assert_eq!(read.playlists.len(), 1);
    assert_eq!(read.skipped_files, 2);
}

#[test]
fn a_byte_order_mark_is_read_past() {
    let data = TempDataFolder::new();
    data.write(
        &format!("smartlists/{}/config.json", Uuid::new_v4()),
        &format!("\u{feff}{}", config("Bom")),
    );

    let read = SmartListFileSystem::new(data.path())
        .expect("fs")
        .read_all();

    assert_eq!(read.playlists[0].common.name, "Bom");
}

#[test]
fn a_saved_playlist_is_written_to_its_folder_and_read_back() {
    let data = TempDataFolder::new();
    let store = store(&data);
    let id = Uuid::new_v4();
    let mut playlist = SmartPlaylistDto::new("TV Shows 2025");
    playlist.common.id = Some(id.simple().to_string().to_uppercase());
    playlist.common.set_media_types(["Episode"]);

    let saved = store.save_playlist(playlist).expect("saves");

    assert_eq!(
        saved.common.id.as_deref(),
        Some(id.to_string().as_str()),
        "a lower-case GUID"
    );
    assert_eq!(saved.common.file_name.as_deref(), Some("config.json"));
    let path = format!("smartlists/{id}/config.json");
    assert_eq!(
        data.read(&path).into_bytes(),
        super::super::model::to_stj_json(&saved).expect("json")
    );
    assert_eq!(data.files(), [path]);
    assert_eq!(store.get_playlist(id), Some(saved));
    assert_eq!(store.get_collection(id), None);
}

#[test]
fn a_save_removes_the_older_copies_and_the_temporary_file() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4();
    data.write(&format!("smartlists/{id}.json"), &config("Flat"));
    data.write(&format!("smartplaylists/{id}.json"), &config("Legacy"));
    data.write(&format!("smartlists/images/{id}/primary.png"), "image");
    let store = store(&data);
    let mut collection = SmartCollectionDto::new("Kids");
    collection.common.id = Some(id.to_string());

    store.save_collection(collection).expect("saves");

    assert_eq!(data.files(), [format!("smartlists/{id}/config.json")]);
    let read = store.get_collection(id).expect("read back");
    assert_eq!(read.common.name, "Kids");
    assert_eq!(read.common.r#type, SmartListType::Collection);
}

#[rstest::rstest]
#[case(None)]
#[case(Some(""))]
#[case(Some("not-a-guid"))]
#[case(Some("00000000-0000-0000-0000-000000000000"))]
fn a_save_refuses_an_id_that_is_not_a_non_empty_guid(#[case] id: Option<&str>) {
    let data = TempDataFolder::new();
    let mut playlist = SmartPlaylistDto::new("x");
    playlist.common.id = id.map(str::to_owned);
    assert!(matches!(
        store(&data).save_playlist(playlist),
        Err(StoreError::InvalidId(_))
    ));
    let mut collection = SmartCollectionDto::new("x");
    collection.common.id = id.map(str::to_owned);
    assert!(matches!(
        store(&data).save_collection(collection),
        Err(StoreError::InvalidId(_))
    ));
}

#[test]
fn a_legacy_single_user_playlist_is_saved_with_user_playlists() {
    let data = TempDataFolder::new();
    let user = Uuid::new_v4();
    let mut playlist = SmartPlaylistDto::new("Mine");
    playlist.common.id = Some(Uuid::new_v4().to_string());
    playlist.common.user_id = Some(user.to_string());
    playlist.jellyfin_playlist_id = Some("abc".to_owned());

    let saved = store(&data).save_playlist(playlist).expect("saves");

    assert_eq!(
        saved.user_playlists,
        Some(vec![UserPlaylistMapping {
            user_id: user.simple().to_string(),
            jellyfin_playlist_id: Some("abc".to_owned()),
        }])
    );
    assert_eq!(saved.common.user_id, None);
    assert_eq!(saved.jellyfin_playlist_id, None);
}

#[test]
fn user_playlists_are_normalized_and_deduplicated() {
    let user = Uuid::new_v4();
    let mut playlist = SmartPlaylistDto::new("Shared");
    playlist.user_playlists = Some(vec![
        UserPlaylistMapping {
            user_id: user.to_string().to_uppercase(),
            jellyfin_playlist_id: Some("first".to_owned()),
        },
        UserPlaylistMapping {
            user_id: user.simple().to_string(),
            jellyfin_playlist_id: Some("second".to_owned()),
        },
        UserPlaylistMapping {
            user_id: "nobody".to_owned(),
            jellyfin_playlist_id: None,
        },
        UserPlaylistMapping {
            user_id: Uuid::nil().to_string(),
            jellyfin_playlist_id: None,
        },
    ]);

    migrate_to_user_playlists(&mut playlist);

    assert_eq!(
        playlist.user_playlists,
        Some(vec![UserPlaylistMapping {
            user_id: user.simple().to_string(),
            jellyfin_playlist_id: Some("first".to_owned()),
        }])
    );
}

#[test]
fn a_list_found_only_by_the_scan_is_still_found() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4();
    let user = Uuid::new_v4();
    // Its folder is named in upper case, so the lookup by path misses it.
    data.write(
        &format!("smartlists/{}/config.json", id.to_string().to_uppercase()),
        &format!(
            r#"{{ "Type": "Playlist", "Name": "Scanned", "Id": "{id}", "UserId": "{user}" }}"#
        ),
    );

    let playlist = store(&data).get_playlist(id).expect("found by the scan");

    assert_eq!(playlist.common.name, "Scanned");
    assert_eq!(
        playlist.user_playlists.expect("migrated")[0].user_id,
        user.simple().to_string()
    );
}

#[test]
fn a_collection_file_without_type_is_not_read_as_a_collection() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4();
    data.write(
        &format!("smartlists/{id}/config.json"),
        &format!(r#"{{ "Name": "Legacy", "Id": "{id}" }}"#),
    );
    let store = store(&data);

    assert_eq!(store.get_collection(id), None);
    assert_eq!(
        store.get_playlist(id).expect("a playlist").common.name,
        "Legacy"
    );
    assert_eq!(store.get_playlist(Uuid::nil()), None);
    assert_eq!(store.get_collection(Uuid::nil()), None);
}

#[test]
fn delete_removes_the_folder_and_every_older_copy() {
    let data = TempDataFolder::new();
    let id = Uuid::new_v4();
    data.write(&format!("smartlists/{id}/config.json"), &config("Doomed"));
    data.write(&format!("smartlists/{id}/primary.png"), "image");
    data.write(&format!("smartlists/{id}.json"), &config("Flat"));
    data.write(&format!("smartplaylists/{id}.json"), &config("Legacy"));
    let keep = Uuid::new_v4();
    data.write(&format!("smartlists/{keep}/config.json"), &config("Kept"));
    let store = store(&data);

    store.delete(id).expect("deletes");

    assert_eq!(data.files(), [format!("smartlists/{keep}/config.json")]);
    assert!(matches!(
        store.delete(Uuid::nil()),
        Err(StoreError::InvalidId(_))
    ));
}

#[rstest::rstest]
#[case("3fa85f64-5717-4562-b3fc-2c963f66afa6", true)]
#[case("3fa85f6457174562b3fc2c963f66afa6", true)]
#[case("{3fa85f64-5717-4562-b3fc-2c963f66afa6}", true)]
#[case("(3fa85f64-5717-4562-b3fc-2c963f66afa6)", true)]
#[case("3FA85F64-5717-4562-B3FC-2C963F66AFA6", true)]
#[case("urn:uuid:3fa85f64-5717-4562-b3fc-2c963f66afa6", false)]
#[case("../../etc", false)]
#[case("", false)]
fn ids_are_guids_in_the_formats_dotnet_reads(#[case] text: &str, #[case] valid: bool) {
    assert_eq!(parse_guid(text).is_some(), valid, "{text}");
}

#[test]
fn paths_refuse_an_id_that_is_not_a_guid() {
    let data = TempDataFolder::new();
    let fs = SmartListFileSystem::new(data.path()).expect("fs");
    assert!(fs.folder_path("../x").is_err());
    assert!(fs.config_path("../x").is_err());
    assert!(fs.flat_path("../x").is_err());
    assert!(fs.legacy_path("../x").is_err());
    assert_eq!(fs.file_path("../x"), None);
    assert_eq!(fs.base_path(), data.path_of("smartlists"));
}
