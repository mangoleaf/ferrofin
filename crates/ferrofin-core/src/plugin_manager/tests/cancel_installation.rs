//! Cancelling a running package install: `InstallationManager`'s
//! `CancelInstallation` and `InstallPackage`'s cancelled path (v12.4
//! `InstallationManager.cs:305-383,412-427`).

use super::*;
use ferrofin_model::updates::InstallationInfo;
use ferrofin_traits::plugins::{PluginArtifactValidator, ValidatedArtifact};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::oneshot;

/// A repository listing `HelloPkg` whose artifact starts and never ends:
/// `started` resolves once its first bytes are sent, `closed` once the
/// server drops that download's connection.
async fn stalled_repo() -> (String, oneshot::Receiver<()>, oneshot::Receiver<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let manifest = manifest_json(&base, "unread", None, TEST_ABI);
    let (start, started) = oneshot::channel();
    let (close, closed) = oneshot::channel();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let n = stream.read(&mut buf).await.unwrap();
            if !String::from_utf8_lossy(&buf[..n]).contains("/plugin.wasm") {
                let answer = http_ok("application/json", manifest.as_bytes());
                stream.write_all(&answer).await.unwrap();
                continue;
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\npart")
                .await
                .unwrap();
            start.send(()).unwrap();
            while stream.read(&mut buf).await.is_ok_and(|n| n > 0) {}
            close.send(()).unwrap();
            return;
        }
    });
    (base, started, closed)
}

/// A cancel stops the download, leaves the version staged before as it was,
/// flags no restart and is announced; another package's changes nothing.
#[tokio::test]
async fn a_cancelled_install_stops_its_download_and_stages_nothing() {
    let (base, started, closed) = stalled_repo().await;
    let (state, wasm) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let staged = wasm.path().join(format!("{PKG_ID}.wasm"));
    std::fs::write(&staged, b"the version before").unwrap();
    let lifecycle = Arc::new(FlagLifecycle(AtomicBool::new(false)));
    let events = Arc::new(Published::default());
    let mgr = Arc::new(
        FerrofinPluginManager::new(Vec::new(), state.path().to_path_buf())
            .with_installer(
                wasm.path().to_path_buf(),
                Arc::new(StubValidator {
                    id: Ok(PKG_ID),
                    abi: TEST_ABI,
                }),
                lifecycle.clone(),
            )
            .with_events(Arc::clone(&events) as Arc<dyn ferrofin_traits::events::EventManager>),
    );
    mgr.set_repositories(vec![repo("test", &format!("{base}/manifest.json"))])
        .await
        .unwrap();

    let mut installing = tokio::spawn({
        let mgr = Arc::clone(&mgr);
        async move { mgr.install_package("HelloPkg", None, None, None).await }
    });
    started.await.expect("the download started");
    mgr.cancel_installation(Uuid::from_u128(1));
    let going_on = tokio::time::timeout(Duration::from_millis(100), &mut installing).await;
    assert!(going_on.is_err(), "another package's cancel: {going_on:?}");
    mgr.cancel_installation(PKG_ID);

    let err = installing.await.unwrap().unwrap_err();
    assert!(matches!(err, ServiceError::Cancelled(_)), "{err}");
    tokio::time::timeout(Duration::from_secs(10), closed)
        .await
        .expect("the download's connection is closed")
        .unwrap();
    assert_eq!(std::fs::read(&staged).unwrap(), b"the version before");
    assert_eq!(std::fs::read_dir(wasm.path()).unwrap().count(), 1);
    assert!(!lifecycle.has_pending_restart(), "no restart is required");
    assert_eq!(mgr.completed_installations(), Vec::new());

    let events = events.0.lock().expect("lock");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, "PluginInstallationCancelled");
    let installation: InstallationInfo = serde_json::from_str(&events[0].1).unwrap();
    assert_eq!(installation.id, PKG_ID);
    assert_eq!(installation.name.as_deref(), Some("HelloPkg"));
    assert_eq!(installation.version.as_deref(), Some("0.10.0"));
}

/// Reports `PKG_ID`, cancelling its install while it validates.
#[derive(Default)]
struct CancellingValidator(OnceLock<std::sync::Weak<FerrofinPluginManager>>);

#[async_trait::async_trait]
impl PluginArtifactValidator for CancellingValidator {
    fn supported_abis(&self) -> &[&str] {
        &[TEST_ABI]
    }
    async fn validate(&self, _bytes: &[u8]) -> Result<ValidatedArtifact, ServiceError> {
        self.0
            .get()
            .and_then(std::sync::Weak::upgrade)
            .expect("manager")
            .cancel_installation(PKG_ID);
        Ok(ValidatedArtifact {
            id: PKG_ID,
            declared_egress: Vec::new(),
            access: Vec::new(),
        })
    }
}

/// A cancel that arrives just as the artifact proves valid still stages
/// nothing.
#[tokio::test]
async fn a_cancel_as_the_artifact_is_validated_stages_nothing() {
    let md5 = ferrofin_common::extensions::md5_hex(b"bytes");
    let (base, _stop) = repo_server(
        |base| manifest_json(base, &md5, None, TEST_ABI),
        b"bytes".to_vec(),
    );
    let (state, wasm) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let lifecycle = Arc::new(FlagLifecycle(AtomicBool::new(false)));
    let validator = Arc::new(CancellingValidator::default());
    let mgr = Arc::new(
        FerrofinPluginManager::new(Vec::new(), state.path().to_path_buf()).with_installer(
            wasm.path().to_path_buf(),
            Arc::clone(&validator) as Arc<dyn PluginArtifactValidator>,
            lifecycle.clone(),
        ),
    );
    validator.0.set(Arc::downgrade(&mgr)).unwrap();
    mgr.set_repositories(vec![repo("test", &format!("{base}/manifest.json"))])
        .await
        .unwrap();

    let err = mgr
        .install_package("HelloPkg", None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Cancelled(_)), "{err}");
    assert_eq!(std::fs::read_dir(wasm.path()).unwrap().count(), 0);
    assert!(!lifecycle.has_pending_restart());
}

/// A cancel with no install running does nothing: the finished install
/// stays, and the next one runs.
#[tokio::test]
async fn a_cancel_after_the_install_finished_changes_nothing() {
    let md5 = ferrofin_common::extensions::md5_hex(b"bytes");
    let rig = install_rig(b"bytes", None, &md5, TEST_ABI, Ok(PKG_ID)).await;
    rig.mgr.cancel_installation(PKG_ID);
    for _ in 0..2 {
        rig.mgr
            .install_package("HelloPkg", None, None, None)
            .await
            .expect("install");
        rig.mgr.cancel_installation(PKG_ID);
    }
    assert_eq!(
        std::fs::read(rig.wasm_dir.join(format!("{PKG_ID}.wasm"))).unwrap(),
        b"bytes"
    );
    assert!(rig.lifecycle.has_pending_restart());
    assert_eq!(rig.mgr.completed_installations().len(), 2);
}
