//! Plugins built for each supported contract version run side by side in one
//! host, and one built for a version the host does not speak is listed, never
//! started.

use std::path::Path;
use std::sync::Arc;

use ferrofin_traits::plugins::{PluginArtifactValidator as _, RegisteredPlugin};
use ferrofin_wasm::bindings::{HostState, Plugin, types, v0_5};
use ferrofin_wasm::contract::{Guest, GuestPre};
use ferrofin_wasm::{
    SUPPORTED_ABIS, TEST_FIXTURE_WAT, WasmArtifactValidator, WasmPluginHost, WasmSettings,
};
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Engine, Store};

mod common;
use common::{
    FIXTURE_OVERVIEW, LookupAnswer, armed, built_for, host_state, metadata_provider_fixture,
    offering,
};

const OLD: &str = "11111111-1111-1111-1111-111111111111";
const NEW: &str = "22222222-2222-2222-2222-222222222222";
const TOO_NEW: &str = "33333333-3333-3333-3333-333333333333";

fn write(dir: &Path, name: &str, version: &str, id: &str) {
    let fixture = TEST_FIXTURE_WAT.replace("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff", id);
    std::fs::write(
        dir.join(format!("{name}.wasm")),
        built_for(version, &fixture),
    )
    .expect("write fixture");
}

/// Loads `dir` off the runtime, as the server does.
async fn load(dir: &Path) -> WasmPluginHost {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || WasmPluginHost::load(&dir, &WasmSettings::default()))
        .await
        .unwrap()
        .unwrap()
}

fn registered(host: &WasmPluginHost, name: &str) -> RegisteredPlugin {
    host.registered_plugins()
        .into_iter()
        .find(|p| p.descriptor.name == name || p.descriptor.id.to_string() == name)
        .unwrap_or_else(|| panic!("plugin {name} is not listed"))
}

#[tokio::test]
async fn plugins_of_both_contract_versions_run_in_one_host() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "old", "0.5.0", OLD);
    write(dir.path(), "new", "0.6.0", NEW);
    let host = load(dir.path()).await;
    assert_eq!(host.plugins().len(), 2, "both versions must load");

    for (id, version) in [(OLD, "0.5.0"), (NEW, "0.6.0")] {
        let listed = registered(&host, id).descriptor;
        assert_eq!(
            listed.description,
            format!("Test plugin (plugin interface {version})")
        );
        assert!(!listed.not_supported);
    }
}

/// A file built for another contract version is listed with the reason, and
/// stays removable, but nothing of it runs. Its segment cache survives: the
/// update that brings the plugin back needs it.
#[tokio::test]
async fn an_unsupported_plugin_is_listed_and_never_started() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "too-old", "0.4.0", OLD);
    write(dir.path(), TOO_NEW, "0.10.0", TOO_NEW);
    write(dir.path(), "current", "0.6.0", NEW);
    let segments = dir.path().join(format!("{OLD}.segments"));
    std::fs::create_dir(&segments).unwrap();

    let host = load(dir.path()).await;
    let running: Vec<String> = host
        .plugins()
        .iter()
        .map(|p| p.descriptor.id.to_string())
        .collect();
    assert_eq!(running, [NEW]);
    assert!(segments.exists());

    for (name, reason) in [
        (
            "too-old",
            "Needs an update: built for plugin interface 0.4.0, and this server supports 0.6.0 \
             and 0.5.0.",
        ),
        (
            TOO_NEW,
            "Needs a newer Ferrofin: built for plugin interface 0.10.0, and this server supports \
             0.6.0 and 0.5.0.",
        ),
    ] {
        let listed = registered(&host, name);
        assert_eq!(listed.descriptor.description, reason);
        assert!(listed.descriptor.not_supported);
        assert_eq!(
            listed.artifact,
            Some(dir.path().join(format!("{name}.wasm")))
        );
    }
    // A repository install names the file by the plugin's id, which is how the
    // update that replaces it is found.
    assert_eq!(
        registered(&host, TOO_NEW).descriptor.id.to_string(),
        TOO_NEW
    );

    let err = WasmArtifactValidator::new(&WasmSettings::default())
        .validate(&built_for("0.4.0", TEST_FIXTURE_WAT))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("plugin interface 0.4.0"), "{err}");
}

/// Instantiates the fixture built for `version`, with an answer in every
/// export it has.
fn guest(version: &str) -> (Store<HostState>, Guest) {
    let engine = Engine::default();
    let mut linker = Linker::new(&engine);
    Plugin::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |s| s).unwrap();
    v0_5::Plugin::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |s| s).unwrap();
    let fixture = offering(
        &metadata_provider_fixture(OLD, "WatDb", "Movie", LookupAnswer::Metadata),
        // What a plugin built for 0.5.0 counts as declaring.
        &["Primary", "Backdrop"],
        &[],
    );
    let component = Component::new(&engine, built_for(version, &fixture)).unwrap();
    let pre = GuestPre::new(&engine, &linker, &component).expect("a supported version");
    assert_eq!(pre.abi(), format!("ferrofin:plugin@{version}"));
    let mut store = Store::new(&engine, host_state(Arc::default()));
    let guest = pre.instantiate(&mut store).unwrap();
    (store, guest)
}

/// What each export of the fixture built for `version` answers.
fn every_export(version: &str) -> Vec<String> {
    let (mut store, guest) = guest(version);
    let s = &mut store;
    let item = || types::ItemSummary {
        id: NEW.to_owned(),
        name: "Big Buck Bunny".to_owned(),
        kind: "Movie".to_owned(),
        path: None,
        parent_id: None,
        run_time_ticks: Some(1),
        genres: vec!["Animation".to_owned()],
        premiere_date: None,
        date_created: None,
        community_rating: Some(7.5),
        production_year: Some(2008),
        is_folder: false,
        played: Some(true),
        is_favorite: None,
        playback_position_ticks: None,
        play_count: None,
        last_played_date: None,
        likes: None,
        artists: Vec::new(),
        album_artists: Vec::new(),
        album: None,
        index_number: None,
        index_number_end: None,
        parent_index_number: None,
        tags: Vec::new(),
        provider_ids: Vec::new(),
        media_type: Some("Video".to_owned()),
        overview: Some("A rabbit.".to_owned()),
        tagline: None,
        official_rating: None,
        critic_rating: None,
        original_title: None,
        sort_name: None,
        studios: Vec::new(),
        series_id: None,
        series_name: None,
        season_id: None,
        season_name: None,
        episode_title: None,
        is_missing: false,
    };
    let lookup = types::MetadataRequest {
        item: item(),
        language: "en".to_owned(),
        country: "US".to_owned(),
        series_provider_ids: Vec::new(),
    };
    let request = types::PluginRequest {
        method: "GET".to_owned(),
        path: "/ping".to_owned(),
        query: String::new(),
        headers: Vec::new(),
        body: None,
        user_id: None,
        is_admin: false,
        is_authenticated: false,
    };
    vec![
        format!("{:?}", guest.call_descriptor(s).unwrap()),
        format!("{:?}", guest.call_default_config(s).unwrap()),
        format!("{:?}", guest.call_tasks(s).unwrap()),
        format!("{:?}", guest.call_config_pages(s).unwrap()),
        format!("{:?}", guest.call_web_transforms(s).unwrap()),
        format!("{:?}", guest.call_scan_targets(s).unwrap()),
        format!("{:?}", guest.call_provider_info(s).unwrap()),
        format!("{:?}", guest.call_declared_egress(s).unwrap()),
        format!("{:?}", guest.call_run_task(s, "boom", None).unwrap()),
        format!("{:?}", guest.call_on_event(s, "Test", "{}").unwrap()),
        format!("{:?}", guest.call_run_task(s, "count", None).unwrap()),
        format!("{:?}", guest.call_run_task(s, "ok", None).unwrap()),
        format!("{:?}", guest.call_handle_request(s, request).unwrap()),
        format!("{:?}", guest.call_remote_images(s, lookup.clone()).unwrap()),
        format!("{:?}", guest.call_scan_media(s, item()).unwrap()),
        format!("{:?}", guest.call_metadata_lookup(s, lookup).unwrap()),
    ]
}

/// A caller of [`Guest`] cannot tell which contract the plugin was built for.
#[test]
fn every_export_answers_alike_whatever_the_contract() {
    let new = every_export("0.6.0");
    let all = new.join("\n");
    for expected in [
        OLD,
        "Greet",
        "fixture-page",
        "WatDb",
        "kaboom",
        FIXTURE_OVERVIEW,
    ] {
        assert!(all.contains(expected), "{expected} is not in {all}");
    }
    assert_eq!(every_export("0.5.0"), new);
}

/// The lookup for an export the contract gained later.
#[test]
fn an_optional_export_is_found_by_name_or_absent() {
    for abi in SUPPORTED_ABIS {
        let (mut store, guest) = guest(abi.rsplit('@').next().unwrap());
        let config = guest
            .optional_export::<(), (String,)>(&mut store, "default-config")
            .unwrap()
            .expect("the fixture exports it");
        assert_eq!(
            config.call(&mut store, ()).unwrap(),
            (r#"{"a":1}"#.to_owned(),)
        );
        assert!(
            guest
                .optional_export::<(), (String,)>(&mut store, "no-such-export")
                .unwrap()
                .is_none()
        );
        assert!(
            guest
                .optional_export::<(u32,), (String,)>(&mut store, "default-config")
                .is_err(),
            "an export of other types is an error, not an absent one"
        );
    }
}

/// What each function of one contract's `host` interface answers a plugin of
/// `state`. The two contracts' types are distinct, so this is a macro.
/// The query is `$query`, the watch state `$update`, and `$items` takes the
/// items out of the query's answer.
macro_rules! every_host_function {
    ($host:path, $types:path, $state:expr, $url:expr, $query:expr, $update:expr, $items:expr) => {{
        use $host as host;
        use $types as t;
        let s: &mut HostState = $state;
        // The stub library's one movie.
        let item = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01".to_owned();
        let user = OLD.to_owned();
        let fetch = t::HttpRequest {
            method: "GET".to_owned(),
            url: $url,
            headers: Vec::new(),
            body: None,
        };
        let window = t::AudioWindow {
            item_id: item.clone(),
            start_ticks: 0,
            duration_ticks: 10_000_000,
            spec: t::AudioSpec {
                sample_rate: 8_000,
                channels: 1,
            },
        };
        let frames = t::FrameRequest {
            item_id: item.clone(),
            timestamps_ticks: vec![0],
            max_dimension: 64,
            format: t::FrameFormat::Gray8,
        };
        let segment = t::MediaSegment {
            segment_type: "Intro".to_owned(),
            start_ticks: 0,
            end_ticks: 10,
        };
        // A plugin changes only a collection it created.
        let collection =
            host::Host::create_collection(s, "Set".to_owned(), vec![item.clone()]).unwrap();
        let text = || b"1\n00:00:01,000 --> 00:00:02,000\nhi\n".to_vec();
        vec![
            format!(
                "{:?}",
                host::Host::log(s, t::LogLevel::Info, "hi".to_owned())
            ),
            format!("{:?}", host::Host::get_config(s)),
            format!("{:?}", host::Host::http_fetch(s, fetch)),
            format!("{:?}", host::Host::query_items(s, $query).map($items)),
            format!(
                "{:?}",
                host::Host::set_state(s, "k".to_owned(), Some(b"v".to_vec()))
            ),
            format!("{:?}", host::Host::get_state(s, "k".to_owned())),
            format!("{:?}", host::Host::next_up(s, user.clone(), 5)),
            format!("{:?}", host::Host::media_info(s, item.clone())),
            format!("{:?}", host::Host::extract_audio(s, window)),
            format!("{:?}", host::Host::extract_frames(s, frames)),
            format!(
                "{:?}",
                host::Host::set_user_data(s, user, item.clone(), $update)
            ),
            format!(
                "{:?}",
                host::Host::write_lyrics(s, item.clone(), "lrc".to_owned(), text())
            ),
            format!(
                "{:?}",
                host::Host::write_subtitles(
                    s,
                    item.clone(),
                    "eng".to_owned(),
                    "srt".to_owned(),
                    text()
                )
            ),
            format!(
                "{:?}",
                host::Host::extract_subtitle_track(s, item.clone(), 2)
            ),
            format!(
                "{:?}",
                host::Host::write_media_segments(s, item.clone(), vec![segment])
            ),
            collection.clone(),
            format!(
                "{:?}",
                host::Host::update_collection(s, collection, vec![item], Vec::new())
            ),
        ]
    }};
}

/// `answer` as a 0.5.0 plugin gets it: without what 0.6.0 added to the one
/// item in it, which follows the watch position.
fn in_0_5(answer: &str) -> String {
    let last = "playback-position-ticks: ";
    match answer.split_once(last) {
        Some((item, rest)) => {
            let (position, _added) = rest.split_once(", ").expect("0.6.0 fields");
            format!("{item}{last}{position} }}])")
        }
        None => answer.to_owned(),
    }
}

/// The 0.5.0 adapter hands every call to the current implementation: same
/// answers, so the same checks and limits.
#[tokio::test(flavor = "multi_thread")]
async fn every_host_function_answers_alike_whatever_the_contract() {
    let handle = tokio::runtime::Handle::current();
    // Trait calls block on the runtime handle, as the plugin thread does.
    tokio::task::spawn_blocking(move || {
        let run = |old: bool| {
            let dir = tempfile::tempdir().unwrap();
            let cell = Arc::new(std::sync::OnceLock::new());
            assert!(cell.set(armed(handle.clone())).is_ok());
            let mut s = host_state(cell);
            s.state_path = Some(dir.path().join("p.state.json"));
            let (url, server) = common::one_shot_http("200 OK", b"pong");
            let kinds = vec!["Movie".to_owned()];
            let answers = if old {
                let query = v0_5::types::ItemQuery {
                    kinds,
                    parent_id: None,
                    search_term: None,
                    limit: Some(5),
                    user_id: None,
                    is_played: None,
                    is_favorite: None,
                    is_resumable: None,
                    genres: Vec::new(),
                    sort_by: None,
                    sort_descending: false,
                    ids: Vec::new(),
                };
                let update = v0_5::types::UserDataUpdate {
                    played: Some(true),
                    favorite: None,
                    playback_position_ticks: None,
                };
                every_host_function!(
                    v0_5::host,
                    v0_5::types,
                    &mut s,
                    url,
                    query,
                    update,
                    |items| items
                )
            } else {
                use ferrofin_wasm::bindings::host;
                let query = types::ItemQuery {
                    kinds,
                    limit: Some(5),
                    ..common::base_item_query()
                };
                let update = common::watched();
                every_host_function!(host, types, &mut s, url, query, update, |page| page.items)
            };
            server.join().unwrap();
            answers
        };
        let new = run(false);
        let expected: Vec<String> = new.iter().map(|answer| in_0_5(answer)).collect();
        assert_eq!(run(true), expected);
        let refused: Vec<&String> = new.iter().filter(|a| a.starts_with("Err")).collect();
        assert_eq!(refused, Vec::<&String>::new());
    })
    .await
    .unwrap();
}
