//! `set-item-links` and `set-hidden-details`: which rules the host takes from a
//! plugin, that it keeps them over a restart, and when they no longer count.

use std::path::Path;
use std::sync::Arc;

use ferrofin_traits::page_rules::{HiddenDetails, HiddenItems, PageRuleStore, PageRules};
use ferrofin_wasm::access::{Caller, Group};
use ferrofin_wasm::bindings::host::Host as _;
use ferrofin_wasm::bindings::{HostState, types};
use ferrofin_wasm::capabilities::Collaborators;
use ferrofin_wasm::{TEST_FIXTURE_WAT, WasmPluginHost, WasmSettings};

mod common;
use common::declaring;

/// The id of the plugin in `TEST_FIXTURE_WAT`.
const FIXTURE: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff";

const ADA: uuid::Uuid = uuid::Uuid::from_u128(0xADA);
const BEN: uuid::Uuid = uuid::Uuid::from_u128(0xBE);

fn link(name: &str) -> types::ItemLink {
    types::ItemLink {
        name: name.to_owned(),
        item_kinds: vec!["Movie".to_owned()],
        provider: "HelloDb".to_owned(),
        template: "https://example.org/movies/{id}".to_owned(),
    }
}

/// The rule hiding `hide` of the item `id`.
fn rule(id: u128, hide: types::HiddenDetails) -> types::HideRule {
    types::HideRule {
        item_id: uuid::Uuid::from_u128(id).to_string(),
        hide,
    }
}

const TITLE: types::HiddenDetails = types::HiddenDetails::TITLE;
const DESCRIPTION: types::HiddenDetails = types::HiddenDetails::DESCRIPTION;

/// What the rules in effect hide from `user`: each item's number, with a `t`
/// when its title is hidden, a `d` for its description, an `a` for its cast and
/// a `c` for its chapters and an `i` for its pictures.
async fn hidden(store: &dyn PageRuleStore, user: uuid::Uuid) -> String {
    let rules = store.in_effect().await.expect("the rules");
    let of_user = rules.iter().filter_map(|rules| rules.hidden.get(&user));
    let mut items: Vec<String> = of_user
        .flat_map(|items: &Arc<HiddenItems>| items.iter())
        .map(|(id, hidden)| {
            let HiddenDetails {
                title,
                description,
                cast,
                chapters,
                images,
            } = *hidden;
            let parts = [
                (title, 't'),
                (description, 'd'),
                (cast, 'a'),
                (chapters, 'c'),
                (images, 'i'),
            ];
            let parts = parts.iter().filter(|(hidden, _)| *hidden);
            let parts: String = parts.map(|(_, letter)| letter).collect();
            format!("{}{parts}", id.as_u128())
        })
        .collect();
    items.sort();
    items.join(" ")
}

/// A plugin's host functions over `store`, saving to `state_path`. Made, used
/// and dropped on a blocking thread, as the plugin's own is.
fn plugin(store: &Arc<dyn PageRuleStore>, state_path: &Path) -> HostState {
    plugin_with(store, state_path, Arc::new(common::StubUsers))
}

/// [`plugin`] on a server with `users`.
fn plugin_with(
    store: &Arc<dyn PageRuleStore>,
    state_path: &Path,
    users: Arc<dyn ferrofin_traits::library::UserManager>,
) -> HostState {
    let cell = Arc::new(std::sync::OnceLock::new());
    let armed = Collaborators {
        page_rules: Arc::clone(store),
        users,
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
async fn only_a_running_plugin_with_the_group_sets_rules() {
    tokio::task::spawn_blocking(refused_calls).await.unwrap();
}

fn refused_calls() {
    let refused = |state: &mut HostState, why: &str| {
        let links = state.set_item_links(vec![link("One")]);
        let hidden = state.set_hidden_details(ADA.to_string(), vec![rule(1, TITLE)]);
        for refused in [links, hidden].map(Result::unwrap_err) {
            assert!(refused.contains(why), "{refused}");
        }
    };
    let mut loading = common::host_state(Arc::new(std::sync::OnceLock::new()));
    refused(&mut loading, "not available during plugin load");

    let dir = tempfile::tempdir().unwrap();
    let mut state = plugin(&common::page_rules(), &dir.path().join("p.state.json"));
    state.groups.remove(&Group::PageRules);
    refused(&mut state, "needs the access group `page-rules`");

    state.groups.insert(Group::PageRules);
    state.caller = Caller::Nobody;
    refused(&mut state, "needs a signed-in user");

    // A web request hides from whoever made it, and from nobody else.
    let mut hide = |caller| {
        state.caller = caller;
        state.set_hidden_details(ADA.to_string(), vec![rule(1, TITLE)])
    };
    let theirs = hide(Caller::User(BEN)).unwrap_err();
    assert_eq!(theirs, "a web request acts only for the user who made it");
    hide(Caller::User(ADA)).unwrap();
    hide(Caller::Administrator(Some(BEN))).unwrap();
    hide(Caller::Background).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_users_rules_replace_theirs_alone_or_change_nothing() {
    let users = common::server_with_users(&["ada", "ben"]).await;
    let (manager, [ada, ben]) = (users.0, <[_; 2]>::try_from(users.1).unwrap());
    let run = move || replace_rules(&manager, ada, ben);
    tokio::task::spawn_blocking(run).await.unwrap();
}

fn replace_rules(
    users: &Arc<dyn ferrofin_traits::library::UserManager>,
    ada: uuid::Uuid,
    ben: uuid::Uuid,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = common::page_rules();
    let of = |user| tokio::runtime::Handle::current().block_on(hidden(store.as_ref(), user));
    let mut state = plugin_with(&store, &dir.path().join("p.state.json"), Arc::clone(users));
    let id = state.plugin_id.parse().unwrap();
    store.add_plugin(id, PageRules::default(), Arc::new(|| true));
    let ada_id = ada.to_string();

    // What several rules hide of an item adds up; a rule hiding nothing is none.
    let rules = vec![
        rule(1, TITLE),
        rule(1, DESCRIPTION),
        rule(2, DESCRIPTION),
        rule(3, types::HiddenDetails::empty()),
        rule(4, types::HiddenDetails::CAST),
        rule(5, types::HiddenDetails::CHAPTERS),
    ];
    state.set_hidden_details(ada_id.clone(), rules).unwrap();
    state
        .set_hidden_details(ben.to_string(), vec![rule(4, TITLE)])
        .unwrap();
    assert_eq!(of(ada), "1td 2d 4a 5c");
    assert_eq!(of(ben), "4t");

    let bad = types::HideRule {
        item_id: "The Cold Ocean".to_owned(),
        hide: TITLE,
    };
    let refused = state.set_hidden_details(ada_id.clone(), vec![rule(5, TITLE), bad]);
    assert!(refused.unwrap_err().contains("item-id"));
    let many = |count| (0..count).map(|id| rule(id, TITLE)).collect::<Vec<_>>();
    let refused = state.set_hidden_details(ada_id.clone(), many(5001));
    assert_eq!(refused.unwrap_err(), "at most 5000 rules per user");
    let stranger = uuid::Uuid::from_u128(0xBAD).to_string();
    let refused = state.set_hidden_details(stranger.clone(), vec![rule(5, TITLE)]);
    assert_eq!(refused.unwrap_err(), format!("no such user {stranger}"));
    // What cannot be saved does not count either.
    let cap = std::mem::replace(&mut state.state_total_cap, 10);
    let refused = state.set_hidden_details(ada_id.clone(), vec![rule(5, TITLE)]);
    assert!(refused.unwrap_err().contains("plugin state would exceed"));
    state.state_total_cap = cap;
    assert_eq!(of(ada), "1td 2d 4a 5c");

    // As many as are allowed fit in one value of the plugin's state.
    state
        .set_hidden_details(ada_id.clone(), many(5000))
        .unwrap();
    assert_eq!(of(ada).split(' ').count(), 5000);
    state.set_hidden_details(ada_id, Vec::new()).unwrap();
    assert_eq!(of(ada), "");
    assert_eq!(of(ben), "4t");
    // Also for a user who is gone: their rules can still be taken away.
    state.set_hidden_details(stranger, Vec::new()).unwrap();
}

/// The fixture declaring `groups`, loaded beside the links saved for it.
async fn restarted(groups: &[&str], saved: bool) -> (WasmPluginHost, Arc<dyn PageRuleStore>) {
    let dir = tempfile::tempdir().unwrap();
    let wat = declaring(TEST_FIXTURE_WAT, groups);
    std::fs::write(dir.path().join("p.wasm"), wat::parse_str(wat).unwrap()).unwrap();
    if saved {
        let state_path = dir.path().join(format!("{FIXTURE}.state.json"));
        tokio::task::spawn_blocking(move || {
            let mut state = plugin(&common::page_rules(), &state_path);
            state.set_item_links(vec![link("Saved")])?;
            for (user, rules) in [
                (ADA, vec![rule(1, TITLE), rule(2, TITLE | DESCRIPTION)]),
                (BEN, vec![rule(3, types::HiddenDetails::all())]),
            ] {
                state.set_hidden_details(user.to_string(), rules)?;
            }
            // One that no longer reads is left out, and only that one.
            ferrofin_wasm::capabilities::set_state(
                Some(&state_path),
                &format!("host:hidden:{}", uuid::Uuid::from_u128(5)),
                Some(b"?".to_vec()),
            )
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
async fn a_restart_brings_the_rules_back_and_a_failure_ends_only_the_links() {
    let (host, store) = restarted(&GROUPS, true).await;
    assert_eq!(hidden(store.as_ref(), ADA).await, "1t 2td");
    assert_eq!(hidden(store.as_ref(), BEN).await, "3tdaci");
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
    // Nobody asked to see these.
    assert_eq!(hidden(store.as_ref(), ADA).await, "1t 2td");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_without_saved_rules_or_without_the_group_has_none() {
    let (_host, store) = restarted(&GROUPS, false).await;
    assert_eq!(names(store.as_ref()).await, "");
    assert_eq!(hidden(store.as_ref(), ADA).await, "");
    // An update that no longer declares the group.
    let (_host, store) = restarted(&GROUPS[..2], true).await;
    assert_eq!(names(store.as_ref()).await, "");
    assert_eq!(hidden(store.as_ref(), ADA).await, "");
}
