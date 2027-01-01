//! What a plugin declares it needs is what it gets: names checked when it is
//! installed, events and items handed over only with their group, and the same
//! worked out for a plugin built before plugins declared anything.

use std::sync::{Arc, Mutex};

use ferrofin_traits::events::{EventConsumer, EventSubscriber, ITEMS_CHANGED};
use ferrofin_traits::plugins::{PluginArtifactValidator as _, PluginManager};
use ferrofin_wasm::access::Group;
use ferrofin_wasm::{
    FORWARDED_EVENTS, NEWER_EVENTS, TEST_FIXTURE_WAT, USER_DATA_SAVED, WasmArtifactValidator,
    WasmPluginHost, WasmSettings,
};
use rstest::rstest;

mod common;
use common::{
    EnabledStub, analyzing_nothing, built_for, declaring, named_provider_fixture, with_0_5_types,
};

/// What a plugin may use without declaring it.
const FREE: [&str; 12] = [
    "log",
    "get-config",
    // Has its own declaration, `declared-egress`.
    "http-fetch",
    "get-state",
    "set-state",
    // Answers only the person asking, about themselves.
    "caller-limits",
    // Name no person and no item but the library one refreshes.
    "RefreshProgress",
    "TaskCompleted",
    "PluginInstalled",
    "PluginUpdated",
    "PluginUninstalled",
    "PendingRestart",
];

/// A host function or an event added later is either given a group or listed
/// as free, never forgotten.
#[test]
fn every_host_function_and_event_is_classified() {
    let wit = include_str!("../wit/ferrofin-plugin.wit");
    let host = wit.split("interface host {").nth(1).unwrap();
    let host = host.split("\n}\n").next().unwrap();
    let functions: Vec<&str> = host
        .lines()
        .filter_map(|line| line.strip_prefix("    ")?.split_once(": func("))
        .map(|(name, _)| name)
        .collect();
    assert_eq!(functions.len(), 29, "{functions:?}");
    let events = FORWARDED_EVENTS.into_iter().chain(NEWER_EVENTS);
    for name in functions.into_iter().chain(events).chain([USER_DATA_SAVED]) {
        assert_ne!(
            Group::behind(name).is_some(),
            FREE.contains(&name),
            "{name} must have a group or be free, not both and not neither"
        );
    }
}

/// What a plugin learns of a person and of what they play: no address, device,
/// token or permission. A field added here is a decision, not an oversight.
#[test]
fn the_records_about_people_hold_no_more_than_agreed() {
    let wit = include_str!("../wit/ferrofin-plugin.wit");
    let fields = |record: &str| -> Vec<&str> {
        let record = wit
            .split(&format!("    record {record} {{\n"))
            .nth(1)
            .unwrap();
        let record = record.split("\n    }\n").next().unwrap();
        let lines = record.lines().map(str::trim);
        let lines = lines.filter(|line| !line.starts_with("///"));
        lines.map(|line| line.split(':').next().unwrap()).collect()
    };
    let user = ["id", "name", "is-administrator", "is-disabled"];
    assert_eq!(fields("user-info"), user);
    let playing = [
        "user-id",
        "user-name",
        "item-id",
        "item-name",
        "client",
        "position-ticks",
        "is-paused",
        "is-transcoding",
    ];
    assert_eq!(fields("playing-info"), playing);
}

/// The names the contract documents are the names the host knows.
#[test]
fn the_contract_documents_every_group() {
    let wit = include_str!("../wit/ferrofin-plugin.wit");
    let documented: Vec<&str> = wit
        .lines()
        .filter_map(|line| line.strip_prefix("    /// - `")?.split_once('`'))
        .map(|(name, _)| name)
        .collect();
    assert_eq!(documented, Group::ALL.map(Group::name));
    // The load log prints them so.
    assert_eq!(format!("{:?}", [Group::NowPlaying]), "[now-playing]");
}

/// The access `component` has, as an install learns it.
async fn access_of(component: &[u8]) -> Result<Vec<String>, String> {
    WasmArtifactValidator::new(&WasmSettings::default())
        .validate(component)
        .await
        .map(|artifact| artifact.access)
        .map_err(|refusal| refusal.to_string())
}

#[tokio::test]
async fn an_install_learns_the_declared_groups() {
    let wat = declaring(TEST_FIXTURE_WAT, &["web-scripts", "library-background"]);
    let access = access_of(&wat::parse_str(wat).unwrap()).await;
    assert_eq!(access.unwrap(), ["library-background", "web-scripts"]);
}

/// The fixture analyzes movies and changes a web file.
#[rstest]
#[case::a_typo(
    &["library-background", "web-scripts", "now-playng"],
    "declared-access names \"now-playng\", which is none of: library-background, users, "
)]
#[case::an_analyzer(&["web-scripts"], "scan-targets needs the access group `library-background`")]
#[case::a_web_change(&["library-background"], "web-transforms needs the access group `web-scripts`")]
#[tokio::test]
async fn an_install_refuses_a_wrong_declaration(#[case] groups: &[&str], #[case] reason: &str) {
    let component = wat::parse_str(declaring(TEST_FIXTURE_WAT, groups)).unwrap();
    let refusal = access_of(&component).await.unwrap_err();
    assert!(refusal.contains(reason), "{refusal}");
}

#[tokio::test]
async fn an_install_refuses_a_page_rule_that_could_never_match() {
    let wat = TEST_FIXTURE_WAT.replace("/admin/members", "/adm%n/members");
    let refusal = access_of(&wat::parse_str(wat).unwrap()).await.unwrap_err();
    assert!(
        refusal.contains("web-access path \"/adm%n\" must start with `/`"),
        "{refusal}"
    );
}

/// A plugin built for 0.5.0 declares nothing, so its access is what it uses:
/// the exports the fixture answers, every event, and the host functions it
/// imports.
#[rstest]
#[case::exports_and_events("", &[])]
#[case::a_free_function(
    r#"(export "set-state" (func (param "key" string) (param "value" (option (list u8))) (result (result (error string)))))"#,
    &[]
)]
#[case::own_lists(
    r#"(export "update-collection" (func (param "collection-id" string) (param "add" (list string)) (param "remove" (list string)) (result (result (error string)))))"#,
    &["own-lists"]
)]
#[case::media_content(
    r#"(export "extract-subtitle-track" (func (param "item-id" string) (param "stream-index" u32) (result (result (list u8) (error string)))))"#,
    &["media-content"]
)]
#[tokio::test]
async fn the_access_of_an_older_plugin_is_worked_out(#[case] import: &str, #[case] more: &[&str]) {
    let config = r#"(instance (export "get-config" (func (result string)))"#;
    let imports = format!(r#"(component (import "ferrofin:plugin/host@0.5.0" {config}{import}))"#);
    // What the fixture declares counts for nothing: 0.5.0 has no such export.
    let fixture = with_0_5_types(&declaring(TEST_FIXTURE_WAT, &["messages"]));
    let component = wat::parse_str(fixture.replacen("(component", &imports, 1)).unwrap();
    let mut want = vec!["library-background", "users", "now-playing"];
    want.extend(more.iter().filter(|group| **group == "own-lists"));
    want.push("web-scripts");
    want.extend(more.iter().filter(|group| **group == "media-content"));
    assert_eq!(access_of(&component).await.unwrap(), want);
}

/// Which events a host subscribed its plugins to.
#[derive(Default)]
struct Subscribed(Mutex<Vec<String>>);

impl EventSubscriber for Subscribed {
    fn subscribe(&self, event_type: &str, _consumer: EventConsumer) {
        self.0.lock().unwrap().push(event_type.to_owned());
    }
}

/// Loads one plugin.
async fn host_of(component: Vec<u8>) -> WasmPluginHost {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("plugin.wasm"), component).unwrap();
    tokio::task::spawn_blocking(move || WasmPluginHost::load(dir.path(), &WasmSettings::default()))
        .await
        .unwrap()
        .unwrap()
}

/// The events `plugin` was subscribed to, under the names it is sent them.
async fn events_of(plugin: Vec<u8>) -> Vec<String> {
    let host = host_of(plugin).await;
    assert_eq!(host.plugins().len(), 1, "the plugin must load");
    let plugins: Arc<dyn PluginManager> = Arc::new(EnabledStub(b"{}".to_vec()));
    let subscribed = Subscribed::default();
    host.subscribe_events(&subscribed, &plugins);
    let mut names = subscribed.0.into_inner().unwrap();
    // A plugin's `LibraryChanged` is the batch before it is split by user.
    for name in &mut names {
        if name == ITEMS_CHANGED {
            "LibraryChanged".clone_into(name);
        }
    }
    names
}

#[rstest]
#[case::none(&[], &[])]
#[case::library(&["library-background"], &["LibraryChanged"])]
#[case::users(
    &["users"],
    &[
        "AuthenticationSucceeded", "UserUpdated", "UserCreated", "UserDeleted",
        "UserPasswordChanged", "UserLockedOut", "AuthenticationFailed",
    ]
)]
#[case::now_playing(
    &["now-playing"],
    &["PlaybackStart", "PlaybackProgress", "PlaybackStopped", "SessionStarted", "SessionEnded"]
)]
#[tokio::test]
async fn events_need_their_group(#[case] groups: &[&str], #[case] events: &[&str]) {
    let mut declared = vec!["web-scripts"];
    declared.extend(groups);
    let wat = declaring(&analyzing_nothing(TEST_FIXTURE_WAT), &declared);
    let sent = events_of(wat::parse_str(wat).unwrap()).await;
    let (free, grouped): (Vec<&str>, Vec<&str>) = sent
        .iter()
        .map(String::as_str)
        .partition(|e| FREE.contains(e));
    assert_eq!(grouped, events);
    assert_eq!(
        free,
        [
            "RefreshProgress",
            "TaskCompleted",
            "PluginInstalled",
            "PluginUpdated",
            "PluginUninstalled",
            "PendingRestart",
        ]
    );
}

/// A plugin built for 0.5.0 goes on receiving every event there was then, and
/// no newer one.
#[tokio::test]
async fn an_older_plugin_receives_the_events_it_was_built_for() {
    let sent = events_of(built_for("0.5.0", TEST_FIXTURE_WAT)).await;
    assert_eq!(sent, FORWARDED_EVENTS);
}

/// The scanner hands every item to a plugin it asks for metadata. A named
/// provider is the administrator's choice per library; any other needs the
/// background library.
#[rstest]
#[case::undeclared(false, &["web-scripts"], "0.6.0", 0)]
#[case::declared(false, &["web-scripts", "library-background"], "0.6.0", 1)]
#[case::named(true, &["web-scripts"], "0.6.0", 1)]
#[case::older(false, &[], "0.5.0", 1)]
#[tokio::test]
async fn being_asked_about_every_item_needs_the_library(
    #[case] named: bool,
    #[case] groups: &[&str],
    #[case] version: &str,
    #[case] asked: usize,
) {
    let fixture = if named {
        named_provider_fixture("11111111-1111-1111-1111-111111111111", "WatDb")
    } else {
        TEST_FIXTURE_WAT.to_owned()
    };
    let fixture = declaring(&analyzing_nothing(&fixture), groups);
    let host = host_of(built_for(version, &fixture)).await;
    assert_eq!(host.plugins().len(), 1, "the plugin must load");
    assert_eq!(host.metadata_providers().len(), asked);
}
