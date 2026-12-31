//! A repository that lists builds for several plugin contract versions: the
//! catalog, an install and an update take the newest build this server runs.

use super::*;
use ferrofin_traits::plugins::{PluginArtifactValidator, ValidatedArtifact};
use rstest::rstest;

const NEW: &str = "ferrofin:plugin@0.6.0";
const OLD: &str = "ferrofin:plugin@0.5.0";
const TOO_NEW: &str = "ferrofin:plugin@0.7.0";
const TOO_OLD: &str = "ferrofin:plugin@0.4.0";
/// What a Jellyfin plugin's repository lists: no plugin contract at all.
const DOTNET: &str = "10.11.0.0";

/// Speaks two contract versions and vets every artifact as `PKG_ID`.
struct TwoVersions;

#[async_trait::async_trait]
impl PluginArtifactValidator for TwoVersions {
    fn supported_abis(&self) -> &[&str] {
        &[NEW, OLD]
    }
    async fn validate(&self, _bytes: &[u8]) -> Result<ValidatedArtifact, ServiceError> {
        Ok(ValidatedArtifact {
            id: PKG_ID,
            declared_egress: Vec::new(),
            access: Vec::new(),
        })
    }
}

/// A manager over one repository listing `builds` (version, `targetAbi`), each
/// at a path naming it, with `installed` loaded from its artifact. The
/// receiver gets the path of every download; the last part keeps the
/// directories and the server.
async fn rig(
    builds: &[(&str, &str)],
    installed: Option<PluginDescriptor>,
) -> (
    FerrofinPluginManager,
    std::sync::mpsc::Receiver<String>,
    ([tempfile::TempDir; 2], std::sync::mpsc::Sender<()>),
) {
    let md5 = ferrofin_common::extensions::md5_hex(b"artifact");
    let builds: Vec<(String, String)> = builds
        .iter()
        .map(|(version, abi)| ((*version).to_owned(), (*abi).to_owned()))
        .collect();
    let (downloads, downloaded) = std::sync::mpsc::channel();
    let (base, stop) = raw_server(move |base| {
        let versions: Vec<serde_json::Value> = builds
            .iter()
            .map(|(version, abi)| {
                serde_json::json!({
                    "version": version, "targetAbi": abi, "checksum": md5,
                    "sourceUrl": format!("{base}/{version}/{abi}.wasm"),
                })
            })
            .collect();
        let manifest =
            serde_json::json!([{"name": "HelloPkg", "guid": PKG_ID, "versions": versions}])
                .to_string();
        Box::new(move |request| {
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            if path == "/manifest.json" {
                return http_ok("application/json", manifest.as_bytes());
            }
            downloads.send(path.to_owned()).unwrap();
            http_ok("application/wasm", b"artifact")
        })
    });
    let (state, wasm) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let plugins = installed
        .into_iter()
        .map(|descriptor| {
            let artifact = wasm.path().join(format!("{PKG_ID}.wasm"));
            std::fs::write(&artifact, b"installed").unwrap();
            RegisteredPlugin::new(descriptor, None).with_artifact(artifact)
        })
        .collect();
    let mgr = FerrofinPluginManager::new(plugins, state.path().to_path_buf()).with_installer(
        wasm.path().to_path_buf(),
        Arc::new(TwoVersions),
        Arc::new(FlagLifecycle(AtomicBool::new(false))),
    );
    mgr.set_repositories(vec![RepositoryInfo {
        name: Some("test".to_owned()),
        url: Some(format!("{base}/manifest.json")),
        enabled: true,
    }])
    .await
    .unwrap();
    (mgr, downloaded, ([state, wasm], stop))
}

/// Every version the catalog lists, in its order.
async fn listed(mgr: &FerrofinPluginManager) -> Vec<String> {
    let packages = mgr.list_packages().await.expect("packages");
    packages
        .into_iter()
        .flat_map(|package| package.versions)
        .map(|version| version.version)
        .collect()
}

/// An install without a version takes the newest build this server runs, and
/// of one version built twice the one for the newer contract.
#[rstest]
#[case::both_builds(&[("1.1.0", NEW), ("1.0.0", OLD)], "/1.1.0/ferrofin:plugin@0.6.0.wasm")]
#[case::only_the_old_build(&[("1.0.0", OLD)], "/1.0.0/ferrofin:plugin@0.5.0.wasm")]
#[case::a_newer_release_for_the_old_contract(
    &[("1.2.0", OLD), ("1.1.0", NEW)],
    "/1.2.0/ferrofin:plugin@0.5.0.wasm"
)]
#[case::one_version_built_twice(
    &[("1.0.0", OLD), ("1.0.0", NEW)],
    "/1.0.0/ferrofin:plugin@0.6.0.wasm"
)]
#[case::a_newest_build_for_a_newer_server(
    &[("2.0.0", TOO_NEW), ("1.0.0", OLD)],
    "/1.0.0/ferrofin:plugin@0.5.0.wasm"
)]
#[case::a_newest_build_for_jellyfin(
    &[("2.0.0", DOTNET), ("1.0.0", OLD)],
    "/1.0.0/ferrofin:plugin@0.5.0.wasm"
)]
#[tokio::test]
async fn an_install_takes_the_newest_build_this_server_runs(
    #[case] builds: &[(&str, &str)],
    #[case] expected: &str,
) {
    let (mgr, downloaded, _keep) = rig(builds, None).await;
    mgr.install_package("HelloPkg", None, None, None)
        .await
        .expect("install");
    assert_eq!(downloaded.try_iter().collect::<Vec<_>>(), [expected]);
}

/// jellyfin-web offers the versions it is given, newest first, so one this
/// server cannot run is left out, and a package without any other is too: the
/// install is then `404`, as upstream answers for a package it does not list.
#[tokio::test]
async fn the_catalog_leaves_out_builds_for_other_contracts() {
    let (mgr, _downloaded, _keep) = rig(
        &[
            ("4.0.0", TOO_NEW),
            ("3.0.0", NEW),
            ("2.0.0", OLD),
            ("1.0.0", TOO_OLD),
        ],
        None,
    )
    .await;
    assert_eq!(listed(&mgr).await, ["3.0.0", "2.0.0"]);

    let (mgr, _downloaded, _keep) = rig(&[("4.0.0", TOO_NEW), ("1.0.0", TOO_OLD)], None).await;
    assert_eq!(listed(&mgr).await, Vec::<String>::new());
    let err = mgr
        .install_package("HelloPkg", None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::NotFound(_)), "{err}");
}

/// "Update Plugins" moves an installed plugin to the newest build this server
/// runs, a file it cannot run (listed as version 0.0.0.0) included.
#[rstest]
#[case::to_the_newer_contract("1.0.0", false, &[("1.1.0", NEW), ("1.0.0", OLD)], Some("1.1.0"))]
#[case::within_the_old_contract("1.0.0", false, &[("1.1.0", OLD)], Some("1.1.0"))]
#[case::not_to_a_newer_server("1.0.0", false, &[("2.0.0", TOO_NEW), ("1.0.0", OLD)], None)]
#[case::from_an_unsupported_file("0.0.0.0", true, &[("1.1.0", NEW), ("1.0.0", OLD)], Some("1.1.0"))]
#[tokio::test]
async fn an_update_takes_the_newest_build_this_server_runs(
    #[case] installed: &str,
    #[case] not_supported: bool,
    #[case] builds: &[(&str, &str)],
    #[case] expected: Option<&str>,
) {
    let installed = PluginDescriptor {
        version: installed.to_owned(),
        not_supported,
        ..descriptor(PKG_ID, "HelloPkg", true)
    };
    let (mgr, _downloaded, _keep) = rig(builds, Some(installed)).await;
    let updates = mgr.available_plugin_updates().await.expect("updates");
    let offered: Vec<&str> = updates.iter().map(|u| u.version.as_str()).collect();
    assert_eq!(offered, expected.into_iter().collect::<Vec<_>>());
}

/// A build staged since the boot waits for the restart: until then the
/// registry still has the old version, and the build for the older contract
/// (or an older release, for an unsupported file) must not replace it
/// (upstream's `CompletedInstallations` check).
#[rstest]
#[case::the_older_contracts_build("1.3.0", &[("1.4.1", NEW), ("1.4.0", OLD)])]
#[case::an_older_release("0.0.0.0", &[("1.4.0", NEW), ("1.3.0", OLD), ("1.2.0", OLD)])]
#[tokio::test]
async fn an_update_staged_since_the_boot_is_not_replaced(
    #[case] installed: &str,
    #[case] builds: &[(&str, &str)],
) {
    let installed = PluginDescriptor {
        version: installed.to_owned(),
        ..descriptor(PKG_ID, "HelloPkg", true)
    };
    let (mgr, _downloaded, _keep) = rig(builds, Some(installed)).await;
    let first = mgr.available_plugin_updates().await.expect("updates");
    let update = &first[0];
    assert_eq!(update.version, builds[0].0);
    mgr.install_package(
        &update.name,
        Some(update.id),
        Some(&update.version),
        update.repository_url.as_deref(),
    )
    .await
    .expect("install");

    let second = mgr.available_plugin_updates().await.expect("updates");
    let offered: Vec<&str> = second.iter().map(|u| u.version.as_str()).collect();
    assert_eq!(offered, Vec::<&str>::new());
}

/// A plugin this server cannot run has no configuration to read or save, as
/// upstream's `plugin?.Instance is IHasPluginConfiguration` answers, so a save
/// cannot overwrite what it stored while it still ran.
#[tokio::test]
async fn an_unsupported_plugin_has_no_configuration() {
    let installed = PluginDescriptor {
        not_supported: true,
        ..descriptor(PKG_ID, "HelloPkg", true)
    };
    let id = installed.id;
    let (mgr, _downloaded, _keep) = rig(&[("1.0.0", OLD)], Some(installed)).await;
    let read = mgr.get_plugin_configuration(id).await.unwrap_err();
    assert!(matches!(read, ServiceError::NotFound(_)), "{read}");
    let saved = mgr
        .set_plugin_configuration(id, b"{}".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(saved, ServiceError::NotFound(_)), "{saved}");
}

/// After going back to an older server, the build it can run is usually one
/// that was installed here before the update, so the rule that never offers a
/// recorded version again does not hold for a plugin that cannot run.
#[rstest]
#[case::cannot_run(true, &["1.4.0"])]
#[case::runs(false, &[])]
#[tokio::test]
async fn an_unsupported_plugin_goes_back_to_a_build_installed_before(
    #[case] not_supported: bool,
    #[case] expected: &[&str],
) {
    let installed = PluginDescriptor {
        version: "0.0.0.0".to_owned(),
        not_supported,
        ..descriptor(PKG_ID, "HelloPkg", true)
    };
    let (mgr, _downloaded, _keep) =
        rig(&[("1.4.1", TOO_NEW), ("1.4.0", NEW)], Some(installed)).await;
    mgr.record_installed_digest(PKG_ID, "1.4.0", String::new());
    let updates = mgr.available_plugin_updates().await.expect("updates");
    let offered: Vec<&str> = updates.iter().map(|u| u.version.as_str()).collect();
    assert_eq!(offered, expected);
}
