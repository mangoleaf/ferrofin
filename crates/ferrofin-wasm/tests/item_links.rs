//! `set-item-links`: which links the host takes from a plugin, that it keeps
//! them over a restart, and when they no longer count.

use std::path::Path;
use std::sync::Arc;

use ferrofin_traits::page_rules::{PageRuleStore, PageRules};
use ferrofin_wasm::access::{Caller, Group};
use ferrofin_wasm::bindings::host::Host as _;
use ferrofin_wasm::bindings::{HostState, types};
use ferrofin_wasm::capabilities::Collaborators;
use ferrofin_wasm::{TEST_FIXTURE_WAT, WasmPluginHost, WasmSettings};

mod common;
use common::declaring;

/// The id of the plugin in `TEST_FIXTURE_WAT`.
const FIXTURE: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff";

fn link(name: &str) -> types::ItemLink {
    types::ItemLink {
        name: name.to_owned(),
        item_kinds: vec!["Movie".to_owned()],
        provider: "HelloDb".to_owned(),
        template: "https://example.org/movies/{id}".to_owned(),
    }
}

/// A plugin's host functions over `store`, saving to `state_path`. Made, used
/// and dropped on a blocking thread, as the plugin's own is.
fn plugin(store: &Arc<dyn PageRuleStore>, state_path: &Path) -> HostState {
    let cell = Arc::new(std::sync::OnceLock::new());
    let armed = Collaborators {
        page_rules: Arc::clone(store),
        ..common::armed(tokio::runtime::Handle::current())
    };
    assert!(cell.set(armed).is_ok());
    let mut state = common::host_state(cell);
    state.state_path = Some(state_path.to_path_buf());
    state
}

/// What the links in effect are called.
async fn names(store: &dyn PageRuleStore) -> String {
    let rules = store.in_effect().await.expect("the rules");
    let links = rules.iter().flat_map(|rules| &rules.item_links);
    let names: Vec<&str> = links.map(|link| link.name.as_str()).collect();
    names.join(" ")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_replaces_the_one_before_it_or_changes_nothing() {
    tokio::task::spawn_blocking(replace_links).await.unwrap();
}

fn replace_links() {
    let shown = |store: &Arc<dyn PageRuleStore>| {
        tokio::runtime::Handle::current().block_on(names(store.as_ref()))
    };
    let dir = tempfile::tempdir().unwrap();
    let store = common::page_rules();
    let mut state = plugin(&store, &dir.path().join("p.state.json"));
    let id = state.plugin_id.parse().unwrap();
    store.add_plugin(id, PageRules::default(), Arc::new(|| true));

    state
        .set_item_links(vec![link("One"), link("Two")])
        .unwrap();
    assert_eq!(shown(&store), "One Two");

    let bad = types::ItemLink {
        template: "javascript:alert({id})".to_owned(),
        ..link("Bad")
    };
    let refused = state.set_item_links(vec![link("Three"), bad]).unwrap_err();
    assert!(refused.starts_with("link 2: "), "{refused}");
    let refused = state.set_item_links(vec![link("Many"); 21]).unwrap_err();
    assert_eq!(refused, "at most 20 links per plugin");
    // What cannot be saved is not shown either.
    state.state_total_cap = 10;
    let refused = state.set_item_links(vec![link("Unsaved")]).unwrap_err();
    assert!(refused.contains("plugin state would exceed"), "{refused}");
    assert_eq!(shown(&store), "One Two");

    state.state_total_cap = 1024 * 1024;
    state.set_item_links(vec![link("Many"); 20]).unwrap();
    assert_eq!(shown(&store), ["Many"; 20].join(" "));
    state.set_item_links(Vec::new()).unwrap();
    assert_eq!(shown(&store), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_running_plugin_with_the_group_sets_links() {
    tokio::task::spawn_blocking(refused_calls).await.unwrap();
}

fn refused_calls() {
    let mut loading = common::host_state(Arc::new(std::sync::OnceLock::new()));
    let refused = loading.set_item_links(vec![link("One")]).unwrap_err();
    assert!(
        refused.contains("not available during plugin load"),
        "{refused}"
    );

    let dir = tempfile::tempdir().unwrap();
    let mut state = plugin(&common::page_rules(), &dir.path().join("p.state.json"));
    state.groups.remove(&Group::PageRules);
    let refused = state.set_item_links(vec![link("One")]).unwrap_err();
    assert!(
        refused.contains("needs the access group `page-rules`"),
        "{refused}"
    );

    state.groups.insert(Group::PageRules);
    state.caller = Caller::Nobody;
    let refused = state.set_item_links(vec![link("One")]).unwrap_err();
    assert!(refused.contains("needs a signed-in user"), "{refused}");
}

/// The fixture declaring `groups`, loaded beside the links saved for it.
async fn restarted(groups: &[&str], saved: bool) -> (WasmPluginHost, Arc<dyn PageRuleStore>) {
    let dir = tempfile::tempdir().unwrap();
    let wat = declaring(TEST_FIXTURE_WAT, groups);
    std::fs::write(dir.path().join("p.wasm"), wat::parse_str(wat).unwrap()).unwrap();
    if saved {
        let state_path = dir.path().join(format!("{FIXTURE}.state.json"));
        tokio::task::spawn_blocking(move || {
            plugin(&common::page_rules(), &state_path).set_item_links(vec![link("Saved")])
        })
        .await
        .unwrap()
        .unwrap();
    }
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(host.plugins()[0].descriptor.id.to_string(), FIXTURE);
    let store = common::page_rules();
    host.set_runtime_collaborators(Collaborators {
        page_rules: Arc::clone(&store),
        ..common::armed(tokio::runtime::Handle::current())
    });
    (host, store)
}

const GROUPS: [&str; 3] = ["library-background", "web-scripts", "page-rules"];

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_brings_the_links_back_until_the_plugin_fails() {
    let (host, store) = restarted(&GROUPS, true).await;
    assert_eq!(
        names(store.as_ref()).await,
        "Saved",
        "before the plugin ran"
    );

    let boom = types::PluginRequest {
        method: "GET".to_owned(),
        path: "/boom".to_owned(),
        query: String::new(),
        headers: Vec::new(),
        body: None,
        user_id: None,
        is_admin: false,
        is_authenticated: false,
    };
    // Three crashes; the call after them waits until the third is counted.
    for _ in 0..4 {
        let crash = host.plugins()[0]
            .handle_request_for_test(boom.clone())
            .await;
        assert!(crash.is_err());
    }
    assert_eq!(
        names(store.as_ref()).await,
        "",
        "the plugin failed for good"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_without_saved_links_or_without_the_group_has_none() {
    let (_host, store) = restarted(&GROUPS, false).await;
    assert_eq!(names(store.as_ref()).await, "");
    // An update that no longer declares the group.
    let (_host, store) = restarted(&GROUPS[..2], true).await;
    assert_eq!(names(store.as_ref()).await, "");
}
