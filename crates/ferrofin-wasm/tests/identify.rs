//! A WASM plugin answers the Identify dialog, end to end: a real
//! `ferrofin:plugin` component with the optional `identify` world (an inline
//! WAT fixture), asked by the server's provider manager beside a built-in
//! provider. What picking its result does is in `metadata_rank`.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::providers::{ItemLookupInfo, RemoteSearchResult};
use ferrofin_providers::{LocalProviderManager, RemoteSearchProvider};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::{PluginArtifactValidator as _, PluginManager};
use ferrofin_traits::providers::{ProviderManager as _, RemoteSearchRequest};
use ferrofin_wasm::{WasmArtifactValidator, WasmPluginHost, WasmSettings};

mod common;
use common::{
    DisabledStub, EnabledStub, FIXTURE_PREMIERE, LookupAnswer, metadata_provider_fixture, searching,
};

/// The plugin's advertised provider name.
const WATDB: &str = "WatDb";

/// The built-in provider beside the plugin: one result for anything.
struct BuiltIn;

#[async_trait]
impl RemoteSearchProvider for BuiltIn {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "BuiltIn"
    }
    fn supports(&self, _kind: BaseItemKind) -> bool {
        true
    }
    async fn get_search_results(
        &self,
        _request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        Ok(vec![RemoteSearchResult {
            name: Some("The built-in result".to_owned()),
            ..RemoteSearchResult::default()
        }])
    }
}

/// A named provider for `kind`, without the `identify` world.
fn provider(kind: &str) -> String {
    metadata_provider_fixture(
        "77777777-7777-7777-7777-777777777777",
        WATDB,
        kind,
        LookupAnswer::Metadata,
    )
}

/// The server's provider manager with the plugin `wat` and [`BuiltIn`].
async fn manager(
    wat: &str,
    plugins: Arc<dyn PluginManager>,
    settings: WasmSettings,
) -> (WasmPluginHost, LocalProviderManager) {
    let dir = tempfile::tempdir().expect("tmp");
    let component = wat::parse_str(wat).expect("the fixture WAT compiles");
    std::fs::write(dir.path().join("watdb.wasm"), component).expect("write the component");
    let path = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || WasmPluginHost::load(&path, &settings))
        .await
        .expect("load task")
        .expect("load the plugins");
    assert_eq!(host.plugins().len(), 1, "the fixture plugin loads");
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        plugins,
        ..common::armed(tokio::runtime::Handle::current())
    });
    let mut providers = host.remote_search_providers();
    providers.push(Arc::new(BuiltIn));
    let manager = LocalProviderManager::default().with_remote_search_providers(providers);
    (host, manager)
}

/// What `manager` finds for `request`: each result, and the names of the
/// providers it is from.
async fn search(
    manager: &LocalProviderManager,
    request: &RemoteSearchRequest,
) -> (Vec<RemoteSearchResult>, Vec<String>) {
    let found = manager
        .remote_search(request)
        .await
        .expect("a search never fails for one provider");
    let from = found
        .iter()
        .map(|r| r.search_provider_name.clone().expect("stamped"))
        .collect();
    (found, from)
}

fn enabled() -> Arc<dyn PluginManager> {
    Arc::new(EnabledStub(b"{}".to_vec()))
}

/// An administrator's search for a `kind` called `name`.
fn request(kind: BaseItemKind, name: &str) -> RemoteSearchRequest {
    RemoteSearchRequest {
        item_kind: kind,
        search_info: ItemLookupInfo {
            name: Some(name.to_owned()),
            year: Some(1999),
            index_number: Some(4),
            metadata_language: Some("DE".to_owned()),
            metadata_country_code: Some("ch".to_owned()),
            ..ItemLookupInfo::default()
        },
        by_administrator: true,
        ..RemoteSearchRequest::default()
    }
}

/// The plugin is asked for the kinds it declares, with all that was typed, and
/// its results stand under its name with the other providers'. Text stays as it
/// is, markup and all: clients escape it. An address the plugin may not name is
/// left out.
#[rstest::rstest]
#[case(BaseItemKind::Movie, "Movie")]
#[case(BaseItemKind::Series, "Series")]
#[case(BaseItemKind::BoxSet, "BoxSet")]
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_results_come_under_its_name(#[case] kind: BaseItemKind, #[case] name: &str) {
    let markup = "<img src=x onerror=alert(1)> \"Matrix\"";
    let (_host, manager) = manager(
        &searching(&provider(name)),
        enabled(),
        WasmSettings::default(),
    )
    .await;
    let mut request = request(kind, markup);
    request.search_info.provider_ids = Some([(markup.to_owned(), markup.to_owned())].into());
    let (found, from) = search(&manager, &request).await;
    assert_eq!(from, [WATDB, WATDB, "BuiltIn"]);

    assert_eq!(found[0].name.as_deref(), Some(markup));
    assert_eq!(found[0].production_year, Some(1999));
    assert_eq!(found[0].overview.as_deref(), Some("de"), "the language");
    assert_eq!(
        found[0]
            .premiere_date
            .map(|date| date.date_naive().to_string()),
        Some(FIXTURE_PREMIERE.to_owned())
    );
    assert_eq!(found[0].image_url, None);
    let ids = found[0].provider_ids.as_ref().expect("ids");
    assert_eq!(ids.get(markup).map(String::as_str), Some(markup));

    assert_eq!(found[1].name.as_deref(), Some(name), "the kind");
    assert_eq!(found[1].production_year, Some(4), "the number");
    assert_eq!(found[1].overview.as_deref(), Some("CH"), "the country");
}

/// Whatever keeps the plugin from answering, the other results still arrive.
#[rstest::rstest]
#[case::it_errs(searching(&provider("Movie")), enabled(), request(BaseItemKind::Movie, "down"))]
#[case::it_traps(searching(&provider("Movie")), enabled(), request(BaseItemKind::Movie, "trap"))]
#[case::it_is_disabled(
    searching(&provider("Movie")),
    Arc::new(DisabledStub(b"{}".to_vec())),
    request(BaseItemKind::Movie, "x")
)]
#[case::it_has_no_search(provider("Movie"), enabled(), request(BaseItemKind::Movie, "x"))]
#[case::it_is_no_named_provider(
    searching(ferrofin_wasm::TEST_FIXTURE_WAT),
    enabled(),
    request(BaseItemKind::Movie, "x")
)]
#[case::another_kind(
    searching(&provider("Movie")),
    enabled(),
    request(BaseItemKind::Series, "x")
)]
#[case::no_administrator_asks(
    searching(&provider("Movie")),
    enabled(),
    RemoteSearchRequest { by_administrator: false, ..request(BaseItemKind::Movie, "x") }
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_does_not_answer_changes_nothing(
    #[case] wat: String,
    #[case] plugins: Arc<dyn PluginManager>,
    #[case] request: RemoteSearchRequest,
) {
    let (_host, manager) = manager(&wat, plugins, WasmSettings::default()).await;
    let (_, from) = search(&manager, &request).await;
    assert_eq!(from, ["BuiltIn"]);
}

/// The other results wait for a busy plugin no longer than one call may take,
/// and a search given up on is not run afterwards: three that ran out their
/// time in a row would disable the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_plugin_does_not_hold_up_the_others() {
    let settings = WasmSettings {
        call_timeout_secs: 2,
        ..WasmSettings::default()
    };
    let (_host, manager) = manager(&searching(&provider("Movie")), enabled(), settings).await;
    let endless = request(BaseItemKind::Movie, "spin");
    let ask = || search(&manager, &endless);
    let ((_, first), (_, second), (_, third), (_, fourth)) =
        tokio::join!(ask(), ask(), ask(), ask());
    for from in [first, second, third, fourth] {
        assert_eq!(from, ["BuiltIn"]);
    }

    // The second may still be running, so an answer can take another try.
    let answerable = request(BaseItemKind::Movie, "x");
    for _ in 0..5 {
        if search(&manager, &answerable).await.1 == [WATDB, WATDB, "BuiltIn"] {
            return;
        }
    }
    panic!("the plugin was disabled");
}

/// A `remote-search` of other types is refused at install, not at each search.
#[tokio::test]
async fn a_search_of_other_types_is_refused_at_install() {
    let wat = provider("Movie").replace(
        "  (export \"descriptor\" (func $descriptor))",
        "  (export \"descriptor\" (func $descriptor))\n  \
         (export \"remote-search\" (func $default-config))",
    );
    let refused = WasmArtifactValidator::new(&WasmSettings::default())
        .validate(&wat::parse_str(&wat).expect("compiles"))
        .await
        .expect_err("another type");
    assert!(
        refused.to_string().contains("interrogation failed"),
        "{refused}"
    );
}
