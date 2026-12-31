//! Host-level tests for the Tier-1b WASM plugin host, driven entirely by
//! **inline WAT fixtures** compiled at test time via the `wat` crate — no
//! `.wasm` binaries in the repo (artifact policy, docs/EXTENSIONS.md).
//!
//! The fixture component implements the plugin world by hand at the
//! canonical-ABI level, and names no contract version, so it runs as the
//! newest. Its `run-task` export dispatches on the
//! task id so one component covers every containment path:
//! `ok` succeeds · `boom` returns an orderly guest error · `trap` hits
//! `unreachable` · `loop` spins forever (epoch deadline) · `grow` asks for
//! ~6 MiB and reports whether the limiter denied it · `count` reports how
//! many events `on-event` has seen (as a single digit in the error string).

use std::path::PathBuf;
use std::sync::Arc;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::EventManager;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::plugins::{PluginDescriptor, PluginImage, PluginManager};
use ferrofin_wasm::{WasmPluginHost, WasmSettings};

mod common;

use ferrofin_wasm::TEST_FIXTURE_WAT as FIXTURE_WAT;

/// Makes the host's `error!`/`warn!` skip-reasons visible in test output.
fn init_test_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("ferrofin_wasm=trace")
        .with_test_writer()
        .try_init();
}

/// Writes `wat` compiled to binary into `dir/{name}.wasm`.
fn write_fixture(dir: &std::path::Path, name: &str, wat_src: &str) -> PathBuf {
    let bytes = wat::parse_str(wat_src).expect("fixture WAT must compile");
    let path = dir.join(format!("{name}.wasm"));
    std::fs::write(&path, bytes).expect("write fixture");
    path
}

/// A plugin manager stub: every plugin enabled, `{}` config.
struct EnabledStub;

#[async_trait::async_trait]
impl PluginManager for EnabledStub {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, id: uuid::Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(Some(PluginDescriptor {
            id,
            enabled: true,
            ..PluginDescriptor::default()
        }))
    }
    async fn enable_plugin(&self, _id: uuid::Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: uuid::Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: uuid::Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, _id: uuid::Uuid) -> Result<Vec<u8>, ServiceError> {
        Ok(b"{}".to_vec())
    }
    async fn set_plugin_configuration(
        &self,
        _id: uuid::Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn plugin_image(&self, _id: uuid::Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<ferrofin_model::updates::RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(
        &self,
    ) -> Result<Vec<ferrofin_model::updates::PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

fn manager() -> Arc<dyn PluginManager> {
    Arc::new(EnabledStub)
}

/// Small settings so the containment tests run fast: 1 s deadline and the
/// least grace (2 s), 2 MiB memory cap (32 pages — the fixture's +96-page
/// grow must be denied).
fn tight_settings() -> WasmSettings {
    WasmSettings {
        call_timeout_secs: 1,
        call_grace_secs: 2,
        memory_limit_mb: 2,
        event_queue_capacity: 8,
        state_limit_mb: 8,
        image_download_mb: 20,
        image_timeout_secs: 30,
        write_content_mb: 2,
        subtitle_extract_mb: 10,
        private_http_allow: Vec::new(),
        reserved_ids: Vec::new(),
        skipped_files: Vec::new(),
    }
}

#[test]
fn loads_the_fixture_and_reads_its_identity() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);

    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert_eq!(host.plugins().len(), 1);

    let plugin = &host.plugins()[0];
    assert_eq!(
        plugin.descriptor.id.to_string(),
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff"
    );
    assert_eq!(plugin.descriptor.name, "Hello");
    assert_eq!(plugin.descriptor.version, "1.2.3");
    assert_eq!(plugin.descriptor.description, "Test plugin");
    assert_eq!(plugin.default_config, b"{\"a\":1}");
    assert_eq!(plugin.tasks.len(), 2);
    assert_eq!(plugin.tasks[0].id, "greet");
    assert_eq!(plugin.tasks[0].category, "Test");
    assert_eq!(plugin.tasks[1].id, "ok");

    let registered = host.registered_plugins();
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].descriptor.name, "Hello");
    // RegisteredPlugin::new normalizes can_uninstall to true (Jellyfin
    // parity) — and for a drop-in .wasm file that is also semantically true.
    assert!(registered[0].descriptor.can_uninstall);
}

#[test]
fn missing_dir_and_garbage_files_load_empty() {
    // Missing directory: an empty host, not an error.
    let host = WasmPluginHost::load(
        std::path::Path::new("/no/such/dir"),
        &WasmSettings::default(),
    )
    .unwrap();
    assert!(host.plugins().is_empty());

    // A file that is not a component is skipped, not fatal.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("junk.wasm"), b"not wasm at all").unwrap();
    // A core module (valid wasm, not a component) is also rejected cleanly.
    let core = wat::parse_str("(module)").unwrap();
    std::fs::write(dir.path().join("core.wasm"), core).unwrap();
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert!(host.plugins().is_empty());
}

#[test]
fn duplicate_plugin_ids_keep_only_the_first() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "a-first", FIXTURE_WAT);
    write_fixture(dir.path(), "b-second", FIXTURE_WAT);
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert_eq!(host.plugins().len(), 1, "same id must load once");
}

/// The fixture re-identified, so two copies can load side by side.
fn fixture_with_id(id: &str) -> String {
    FIXTURE_WAT.replace("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff", id)
}

#[test]
fn a_control_character_in_the_descriptor_name_skips_only_that_file() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    // A WIT string may hold U+0000. The name once became the runtime
    // thread's name, whose interior NUL panicked the whole batch.
    write_fixture(
        dir.path(),
        "a-nul",
        &FIXTURE_WAT.replace(
            r#"(data (i32.const 64)  "Hello")"#,
            r#"(data (i32.const 64)  "He\00lo")"#,
        ),
    );
    write_fixture(
        dir.path(),
        "b-good",
        &fixture_with_id("11111111-1111-1111-1111-111111111111"),
    );
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    let ids: Vec<String> = host
        .plugins()
        .iter()
        .map(|p| p.descriptor.id.to_string())
        .collect();
    assert_eq!(ids, ["11111111-1111-1111-1111-111111111111"]);
}

#[test]
fn a_file_squatting_a_compiled_in_id_is_never_loaded() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "squatter", FIXTURE_WAT);
    let compiled_in: uuid::Uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff".parse().unwrap();
    let settings = WasmSettings::default().with_reserved_ids([compiled_in]);
    let host = WasmPluginHost::load(dir.path(), &settings).unwrap();
    // Every surface is built from the loaded set, so none is wired for it:
    // no tasks, providers, registry entry, or web route.
    assert!(host.plugins().is_empty());
    assert!(host.scheduled_tasks(&manager()).is_empty());
    assert!(host.metadata_providers().is_empty());
    assert!(host.registered_plugins().is_empty());
}

/// A file an uninstall marked for deletion and the start could not delete is
/// not loaded (`PluginStatus.Deleted`); the others in the directory are.
#[test]
fn a_file_marked_deleted_is_never_loaded() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "marked", FIXTURE_WAT);
    write_fixture(
        dir.path(),
        "other",
        &fixture_with_id("11111111-1111-1111-1111-111111111111"),
    );
    let settings = WasmSettings::default().with_skipped_files(vec![dir.path().join("marked.wasm")]);
    let host = WasmPluginHost::load(dir.path(), &settings).unwrap();
    let ids: Vec<String> = host
        .plugins()
        .iter()
        .map(|p| p.descriptor.id.to_string())
        .collect();
    assert_eq!(ids, ["11111111-1111-1111-1111-111111111111"]);
}

/// A segment cache as `CachedMediaSegmentProvider` leaves it: its identity
/// marker and one item's segments.
fn write_segment_cache(dir: &std::path::Path, id: &str) -> PathBuf {
    let cache = dir.join(format!("{id}.segments"));
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(cache.join("producer.json"), format!("\"{id}\"")).unwrap();
    std::fs::write(cache.join(format!("{}.json", uuid::Uuid::new_v4())), b"[]").unwrap();
    cache
}

/// An uninstall used to leave the plugin's segment cache behind, and the
/// plugin installed again served it before analysing anything. A start
/// with the plugin not installed removes the cache, and only it: a loaded
/// plugin's cache and names the cache is never written under stay.
#[test]
fn a_start_removes_the_segment_caches_of_plugins_not_installed() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff";
    let left_behind = write_segment_cache(dir.path(), id);
    let other_names = [
        "CCCCCCCC-CCCC-CCCC-CCCC-CCCCCCCCCCCC.segments",
        "dddddddddddddddddddddddddddddddd.segments",
        "notes.segments",
    ];
    for name in other_names {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    let a_file = dir
        .path()
        .join("11111111-1111-1111-1111-111111111111.segments");
    std::fs::write(&a_file, b"").unwrap();
    // A link is never followed out of the directory, nor removed.
    #[cfg(unix)]
    let (link, outside) = {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.json"), b"[]").unwrap();
        let link = dir
            .path()
            .join("33333333-3333-3333-3333-333333333333.segments");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        (link, outside)
    };

    // No plugin file at all: the start that builds no runtime sweeps too.
    WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert!(
        !left_behind.exists(),
        "the uninstalled plugin's cache is removed"
    );
    for name in other_names {
        assert!(dir.path().join(name).exists(), "{name} is not a cache name");
    }
    assert!(a_file.exists(), "a file is never a cache");
    #[cfg(unix)]
    {
        assert!(link.symlink_metadata().is_ok(), "the link stays");
        assert!(outside.path().join("keep.json").exists());
    }

    // Installed again, it is no segment provider until it analyses.
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let orphan = write_segment_cache(dir.path(), "22222222-2222-2222-2222-222222222222");
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert!(host.media_segment_providers(&manager()).is_empty());
    assert!(!orphan.exists(), "removed beside a loaded plugin too");

    // A loaded plugin's own cache stays.
    let own = write_segment_cache(dir.path(), id);
    drop(host);
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert!(own.exists());
    assert_eq!(host.media_segment_providers(&manager()).len(), 1);
}

/// A plugin file that fails to load has an id nobody read, so its cache
/// cannot be told from an orphan: that start removes none.
#[test]
fn a_plugin_file_that_fails_to_load_keeps_every_segment_cache() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("junk.wasm"), b"not wasm at all").unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let cache = write_segment_cache(dir.path(), "22222222-2222-2222-2222-222222222222");
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert_eq!(host.plugins().len(), 1);
    assert!(cache.exists());
}

/// A file refused after its id was read (here it squats a compiled-in id; an
/// upgrade can also refuse its provider name) is still there: its cache stays.
#[test]
fn a_refused_plugin_file_keeps_its_segment_cache() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff";
    write_fixture(dir.path(), "squatter", FIXTURE_WAT);
    let cache = write_segment_cache(dir.path(), id);
    let settings = WasmSettings::default().with_reserved_ids([id.parse().unwrap()]);
    let host = WasmPluginHost::load(dir.path(), &settings).unwrap();
    assert!(host.plugins().is_empty());
    assert!(cache.exists());
}

/// Records the registrations a host makes into the `/web` pipeline.
#[derive(Default)]
struct RecordingTransforms(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl ferrofin_traits::plugins::FileTransformationService for RecordingTransforms {
    async fn needs_transformation(&self, _path: &str) -> bool {
        false
    }
    async fn run_transformation(&self, _path: &str, contents: String) -> String {
        contents
    }
    async fn add_transformation(
        &self,
        _id: uuid::Uuid,
        file_name_pattern: &str,
        _transformer: Arc<dyn ferrofin_traits::plugins::FileTransformer>,
    ) {
        self.0.lock().unwrap().push(file_name_pattern.to_owned());
    }
    async fn add_endpoint_transformation(&self, _id: uuid::Uuid, _pattern: &str, _endpoint: &str) {}
    async fn remove_transformation(&self, _id: uuid::Uuid) {}
}

#[tokio::test]
async fn a_blank_web_transform_search_is_refused_at_registration() {
    let dir = tempfile::tempdir().unwrap();
    // An empty `search` matches at every char boundary, so `replace` would
    // land between every byte of the served file.
    write_fixture(
        dir.path(),
        "blank",
        &FIXTURE_WAT.replace(
            "(i32.store (i32.const 1036) (i32.const 3))",
            "(i32.store (i32.const 1036) (i32.const 0))",
        ),
    );
    write_fixture(
        dir.path(),
        "normal",
        &fixture_with_id("11111111-1111-1111-1111-111111111111"),
    );
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(host.plugins().len(), 2);
    let recorded = Arc::new(RecordingTransforms::default());
    let service: Arc<dyn ferrofin_traits::plugins::FileTransformationService> = recorded.clone();
    host.register_web_transforms(&service, &manager()).await;
    assert_eq!(
        *recorded.0.lock().unwrap(),
        ["fixture.txt"],
        "only the normal plugin's transform is registered"
    );
}

#[tokio::test]
async fn a_web_transform_pattern_that_is_not_a_regex_is_refused_at_registration() {
    let dir = tempfile::tempdir().unwrap();
    // A glob is not a pattern: `*.chunk.txt` is an invalid regex, which the
    // pipeline would match against nothing, silently. (Same byte length as
    // `fixture.txt`: the WAT stores the pattern's length.)
    write_fixture(
        dir.path(),
        "glob",
        &FIXTURE_WAT.replace(
            r#"(data (i32.const 448) "fixture.txt")"#,
            r#"(data (i32.const 448) "*.chunk.txt")"#,
        ),
    );
    write_fixture(
        dir.path(),
        "normal",
        &fixture_with_id("11111111-1111-1111-1111-111111111111"),
    );
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(host.plugins().len(), 2);
    let recorded = Arc::new(RecordingTransforms::default());
    let service: Arc<dyn ferrofin_traits::plugins::FileTransformationService> = recorded.clone();
    host.register_web_transforms(&service, &manager()).await;
    assert_eq!(
        *recorded.0.lock().unwrap(),
        ["fixture.txt"],
        "only the regex pattern is registered"
    );
}

use common::named_provider_fixture;

#[test]
fn colliding_provider_names_are_refused_at_load() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    // Loads: a well-behaved named provider (also proves the patched WAT is a
    // valid some(provider-descriptor), so the two skips below are the name
    // check and not an ABI decode failure).
    write_fixture(
        dir.path(),
        "a-acme",
        &named_provider_fixture("11111111-1111-1111-1111-111111111111", "AcmeDb"),
    );
    // Skipped: rides a built-in fetcher's checkbox/order (case-insensitive).
    write_fixture(
        dir.path(),
        "b-tmdb",
        &named_provider_fixture("22222222-2222-2222-2222-222222222222", "themoviedb"),
    );
    // Skipped: the name is already taken by the first plugin.
    write_fixture(
        dir.path(),
        "c-acme-again",
        &named_provider_fixture("33333333-3333-3333-3333-333333333333", "acmedb"),
    );
    // Skipped: a padded built-in name — HTML collapses the whitespace, so
    // this would render as the real TMDB entry. Normalized before the check.
    write_fixture(
        dir.path(),
        "d-padded",
        &named_provider_fixture("44444444-4444-4444-4444-444444444444", " TheMovieDb "),
    );
    // Skipped: an empty name (a blank-labelled fetcher).
    write_fixture(
        dir.path(),
        "e-empty",
        &named_provider_fixture("55555555-5555-5555-5555-555555555555", ""),
    );
    // Skipped: the built-in frame grab's name ("Screen Grabber"), any casing.
    // It is also on the new-library allowlist, so it would start ticked in a
    // new library, unlike every other plugin.
    write_fixture(
        dir.path(),
        "f-screen-grabber",
        &named_provider_fixture("77777777-7777-7777-7777-777777777777", "screen grabber"),
    );

    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert_eq!(
        host.plugins().len(),
        1,
        "reserved/taken/empty/padded/allowlisted provider names must be skipped"
    );
    let info = host.plugins()[0]
        .provider_info
        .as_ref()
        .expect("the surviving plugin is the named provider");
    assert_eq!(info.name, "AcmeDb");
    assert!(
        info.supported_kinds.is_empty(),
        "{:?}",
        info.supported_kinds
    );
}

#[test]
fn a_padded_provider_name_is_trimmed_before_use() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    // A leading/trailing-space name that does NOT collide is accepted, but
    // stored trimmed — the gate and the dashboard must see the same string.
    write_fixture(
        dir.path(),
        "spacey",
        &named_provider_fixture("66666666-6666-6666-6666-666666666666", "  Spacey DB  "),
    );
    let host = WasmPluginHost::load(dir.path(), &WasmSettings::default()).unwrap();
    assert_eq!(host.plugins().len(), 1);
    assert_eq!(
        host.plugins()[0].provider_info.as_ref().unwrap().name,
        "Spacey DB",
        "the stored name is trimmed"
    );
}

#[tokio::test]
async fn run_task_ok_and_guest_error_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();

    let tasks = host.scheduled_tasks(&manager());
    assert_eq!(tasks.len(), 2, "both advertised tasks get adapters");
    let task = &tasks[0];
    assert_eq!(task.name(), "Greet");
    assert!(task.key().starts_with("wasm-aaaaaaaa"));

    // The ok path succeeds...
    host.plugins()[0]
        .run_task_for_test("ok".to_owned())
        .await
        .expect("the fixture's ok task must succeed");
    // ...and an orderly guest `err(string)` round-trips its message.
    let err = host.plugins()[0]
        .run_task_for_test("boom".to_owned())
        .await
        .unwrap_err();
    assert_eq!(err, "kaboom");

    // The fixture's advertised task id is `greet` (len 5 → the `count`
    // branch), so the adapter path surfaces the guest error as a
    // ServiceError carrying the guest's message ('0' events seen so far).
    let progress = ferrofin_core::TaskProgress::default();
    let err = task.execute(&progress).await.unwrap_err();
    assert!(
        err.to_string().contains('0'),
        "count task reports 0 events seen, got: {err}"
    );

    // A run stopped before its guest call makes none.
    progress.cancel_token().cancel();
    task.execute(&progress).await.expect("not called");
    assert!(progress.was_stopped());
}

#[tokio::test]
async fn events_published_on_the_manager_reach_the_guest() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();

    let events = ferrofin_core::FerrofinEventManager::new();
    host.subscribe_events(&events, &manager());

    // Two real deliveries...
    events.publish("PlaybackStart", "{}").await.unwrap();
    events.publish("PlaybackStopped", "{}").await.unwrap();
    // ...must be visible to the guest. Delivery is async (spawn + queue +
    // actor thread), so poll the guest's counter until it reaches 2.
    let task = &host.scheduled_tasks(&manager())[0];
    let progress = ferrofin_core::TaskProgress::default();
    let mut seen = String::new();
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let err = task.execute(&progress).await.unwrap_err().to_string();
        if err.contains('2') {
            seen = err;
            break;
        }
    }
    assert!(seen.contains('2'), "guest never saw both events");
}

/// A `run-task` branch for the fixture: 'c'fg answers err(the string `on-event`
/// kept at 2240, as ptr and len).
const KEPT_STRING_TASK: &str = r";; 'c'fg
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 99))
        (then
          (i32.store (i32.const 768) (i32.const 1))
          (i32.store (i32.const 772) (i32.load (i32.const 2240)))
          (i32.store (i32.const 776) (i32.load (i32.const 2244)))
          (return (i32.const 768))))
      ;; len-4 ids dispatch on the first byte";

/// The fixture with `on-event` also calling the real `get-config` import and
/// keeping its answer. The extra `run-task` id `cfg` returns that answer as
/// its error (empty until an event has run).
fn config_reader_wat() -> String {
    let prelude = r#"
  (type $host-interface (instance
    (type $get-config (func (result string)))
    (export "get-config" (func (type $get-config)))
  ))
  (import "ferrofin:plugin/host@0.6.0" (instance $host (type $host-interface)))
  (alias export $host "get-config" (func $get-config))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 32768))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $ret i32)
      (local.set $ret (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (local.get 3)))
      (local.get $ret)))
  (core instance $mem (instantiate $mem))
  (core func $get-config (canon lower (func $get-config) (memory (core memory $mem "memory")) (realloc (core func $mem "realloc")) string-encoding=utf8))
  (core instance $host-lowered (export "get-config" (func $get-config)))
"#;
    let imports = r#"(core module $m
    (import "host" "get-config" (func $get-config (param i32)))"#;
    // get-config's answer lands as (ptr, len) at 2240.
    let on_event = "(global.set $events (i32.add (global.get $events) (i32.const 1)))
      (call $get-config (i32.const 2240)))";
    let tasks = KEPT_STRING_TASK;
    FIXTURE_WAT
        .replace(
            "(memory (export \"memory\") 1)",
            "(import \"mem\" \"memory\" (memory 1)) (export \"memory\" (memory 0))",
        )
        .replace("(core module $m", imports)
        .replace(
            "(global.set $events (i32.add (global.get $events) (i32.const 1))))",
            on_event,
        )
        .replace(";; len-4 ids dispatch on the first byte", tasks)
        .replace(
            "(core instance $i (instantiate $m))",
            "(core instance $i (instantiate $m (with \"mem\" (instance $mem)) (with \"host\" (instance $host-lowered))))",
        )
        .replace("(component", &format!("(component{prelude}"))
}

/// `get-config` inside `on-event` answers the plugin's saved configuration,
/// not the `{}` the instance starts with or an earlier call's snapshot.
#[tokio::test]
async fn on_event_sees_the_saved_configuration() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", &config_reader_wat());
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();

    let saved: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(br#"{"k":"v"}"#.to_vec()));
    let events = ferrofin_core::FerrofinEventManager::new();
    host.subscribe_events(&events, &saved);
    events.publish("PlaybackStart", "{}").await.unwrap();

    // Read back through the test seam, whose own snapshot is `{}`: the
    // scheduled-task adapter would hand the guest the saved configuration
    // itself and hide the bug.
    let plugin = &host.plugins()[0];
    let mut seen = String::new();
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = plugin
            .run_task_for_test("cfg".to_owned())
            .await
            .unwrap_err();
        if !seen.is_empty() {
            break;
        }
    }
    assert_eq!(seen, r#"{"k":"v"}"#, "get-config inside on-event");
}

/// `UserUpdated` tells a plugin the user's id and nothing else, when a policy
/// save changes what they may open.
#[tokio::test]
async fn a_user_update_reaches_the_guest_as_the_users_id_alone() {
    use ferrofin_traits::library::UserManager as _;
    let keeps_payload = FIXTURE_WAT
        .replace(
            "(global.set $events (i32.add (global.get $events) (i32.const 1))))",
            "(i32.store (i32.const 2240) (local.get $pp))
             (i32.store (i32.const 2244) (local.get $pl)))",
        )
        .replace(";; len-4 ids dispatch on the first byte", KEPT_STRING_TASK);
    let dir = tempfile::tempdir().unwrap();
    write_fixture(
        dir.path(),
        "hello",
        &common::declaring(
            &keeps_payload,
            &["library-background", "web-scripts", "users"],
        ),
    );
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();

    let events = ferrofin_core::FerrofinEventManager::new();
    host.subscribe_events(&events, &manager());
    let users = ferrofin_core::FerrofinUserManager::new(ferrofin_db::test_support::test_db().await)
        .with_events(Arc::new(events));
    let user = users.create_user("viewer").await.unwrap();
    let id: uuid::Uuid = user.id.parse().unwrap();
    let mut policy = users
        .get_user_dto(&user, None)
        .await
        .unwrap()
        .policy
        .unwrap();
    policy.enable_all_folders = false;
    users.update_policy(id, &policy).await.unwrap();

    let plugin = &host.plugins()[0];
    let mut seen = String::new();
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = plugin
            .run_task_for_test("cfg".to_owned())
            .await
            .unwrap_err();
        if !seen.is_empty() {
            break;
        }
    }
    assert_eq!(seen, format!("\"{id}\""));
}

/// A plugin's `LibraryChanged` is each batch of library changes the notifier
/// publishes in process (`ItemsChanged`). The client push never crosses the
/// bus, so a `LibraryChanged` published there reaches no plugin.
#[tokio::test]
async fn library_changes_reach_the_guest_from_the_notifiers_batches() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();

    let events = ferrofin_core::FerrofinEventManager::new();
    host.subscribe_events(&events, &manager());
    events.publish("LibraryChanged", "{}").await.unwrap();
    events
        .publish(ferrofin_core::library_changed_notifier::ITEMS_CHANGED, "{}")
        .await
        .unwrap();
    events.publish("PlaybackStart", "{}").await.unwrap();

    let task = &host.scheduled_tasks(&manager())[0];
    let progress = ferrofin_core::TaskProgress::default();
    let count = || async { task.execute(&progress).await.unwrap_err().to_string() };
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let seen = count().await;
        if seen.contains('2') || seen.contains('3') {
            break;
        }
    }
    // Long enough for a third delivery to land, were there one.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let seen = count().await;
    assert!(
        seen.contains('2') && !seen.contains('3'),
        "the guest should see the batch and the playback event only: {seen}"
    );
}

#[tokio::test]
async fn memory_limiter_denies_growth_beyond_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();

    // Drive run-task("grow") through the runtime via a scheduled task run is
    // not possible (the advertised id is `greet`), so use the host's plugins
    // handle directly through the public adapter path: build a fake task
    // list is unnecessary — instead assert via the guest report string.
    let outcome = host.plugins()[0].run_task_for_test("grow".to_owned()).await;
    assert_eq!(
        outcome.unwrap_err(),
        "grow-denied",
        "the 2 MiB limiter must deny a 6 MiB grow"
    );
}

#[tokio::test]
async fn epoch_deadline_interrupts_a_spinning_guest_and_breaker_trips() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin = &host.plugins()[0];

    // 1st failure: the infinite loop is interrupted by the 1 s deadline.
    let started = std::time::Instant::now();
    let err = plugin
        .run_task_for_test("loop".to_owned())
        .await
        .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "deadline did not interrupt the guest"
    );
    assert!(
        err.contains("plugin call failed"),
        "unexpected error: {err}"
    );

    // 2nd + 3rd failures: traps. The breaker (limit 3) must now be open.
    for _ in 0..2 {
        let _ = plugin.run_task_for_test("trap".to_owned()).await;
    }
    let err = plugin.run_task_for_test("ok".to_owned()).await.unwrap_err();
    assert!(
        err.contains("disabled until restart"),
        "breaker should be open after 3 consecutive failures, got: {err}"
    );
}

/// The fixture plus real `wasi:clocks/monotonic-clock` + `wasi:io/poll`
/// imports, shaped like a std guest's. Extra `run-task` ids: `slep` loops
/// on `subscribe-duration(u64::MAX).block()` (`std::thread::sleep(MAX)`),
/// `wait` does the same with a far-future `subscribe-instant`, and `nap!`
/// blocks 10 ms, then succeeds.
fn clock_sleeper_wat() -> String {
    let prelude = r#"
  (type $poll-interface (instance
    (export "pollable" (type $pollable (sub resource)))
    (type $borrowed (borrow $pollable))
    (type $block (func (param "self" $borrowed)))
    (export "[method]pollable.block" (func (type $block)))
  ))
  (import "wasi:io/poll@0.2.0" (instance $poll (type $poll-interface)))
  (alias export $poll "pollable" (type $pollable))
  (type $clock-interface (instance
    (alias outer 1 $pollable (type $outer-pollable))
    (export "pollable" (type $pollable (eq $outer-pollable)))
    (type $owned (own $pollable))
    (type $subscribe (func (param "when" u64) (result $owned)))
    (export "subscribe-duration" (func (type $subscribe)))
    (export "subscribe-instant" (func (type $subscribe)))
  ))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clock (type $clock-interface)))
  (alias export $clock "subscribe-duration" (func $subscribe-duration))
  (alias export $clock "subscribe-instant" (func $subscribe-instant))
  (alias export $poll "[method]pollable.block" (func $block))
  (core func $subscribe-duration (canon lower (func $subscribe-duration)))
  (core func $subscribe-instant (canon lower (func $subscribe-instant)))
  (core func $block (canon lower (func $block)))
  (core instance $wasi
    (export "subscribe-duration" (func $subscribe-duration))
    (export "subscribe-instant" (func $subscribe-instant))
    (export "block" (func $block)))
"#;
    let imports = r#"(core module $m
    (import "wasi" "subscribe-duration" (func $subscribe-duration (param i64) (result i32)))
    (import "wasi" "subscribe-instant" (func $subscribe-instant (param i64) (result i32)))
    (import "wasi" "block" (func $block (param i32)))"#;
    let tasks = r";; 's'lep / 'w'ait: wait forever, like a std guest's sleep loop
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 115))
        (then (loop $again
          (call $block (call $subscribe-duration (i64.const -1)))
          (br $again))))
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 119))
        (then (loop $again
          (call $block (call $subscribe-instant (i64.const -1)))
          (br $again))))
      ;; 'n'ap: a 10 ms sleep well inside the deadline, then ok
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 110))
        (then
          (call $block (call $subscribe-duration (i64.const 10000000)))
          (i32.store (i32.const 768) (i32.const 0))
          (i32.store (i32.const 772) (i32.const 0))
          (i32.store (i32.const 776) (i32.const 0))
          (return (i32.const 768))))
      ;; len-4 ids dispatch on the first byte";
    FIXTURE_WAT
        .replace("(core module $m", imports)
        .replace(";; len-4 ids dispatch on the first byte", tasks)
        .replace(
            "(core instance $i (instantiate $m))",
            "(core instance $i (instantiate $m (with \"wasi\" (instance $wasi))))",
        )
        .replace("(component", &format!("(component{prelude}"))
}

#[tokio::test]
async fn a_guest_waiting_on_a_wasi_clock_is_held_to_the_call_deadline() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "sleeper", &clock_sleeper_wat());
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin = &host.plugins()[0];

    // A short sleep inside the budget is untouched.
    plugin.run_task_for_test("nap!".to_owned()).await.unwrap();

    // An unbounded wait in host code must still end at the 1 s deadline.
    for task in ["slep", "wait"] {
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            plugin.run_task_for_test(task.to_owned()),
        )
        .await
        .unwrap_or_else(|_| panic!("`{task}` blocked in a WASI clock past the call deadline"));
        let err = outcome.unwrap_err();
        assert!(err.contains("plugin call failed"), "{task}: {err}");
    }
}

#[test]
fn a_descriptor_waiting_on_a_wasi_clock_cannot_hang_loading() {
    let dir = tempfile::tempdir().unwrap();
    let wat = clock_sleeper_wat().replace(
        "(func (export \"descriptor\") (result i32)",
        "(func (export \"descriptor\") (result i32)
      (loop $again (call $block (call $subscribe-duration (i64.const -1))) (br $again))",
    );
    write_fixture(dir.path(), "sleeper", &wat);
    // A plain thread, not spawn_blocking: if load hangs, the test must fail
    // rather than wait on the blocking pool's shutdown forever.
    let (tx, rx) = std::sync::mpsc::channel();
    let path = dir.path().to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(WasmPluginHost::load(&path, &tight_settings()));
    });
    let host = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("plugin load blocked in a WASI clock past the call deadline")
        .unwrap();
    assert!(
        host.plugins().is_empty(),
        "the stuck plugin must be skipped"
    );
}

/// The fixture plus two real `ferrofin:plugin/host` imports. Extra
/// `run-task` ids: `hold` reads a state key (`get-state`, a file read with no
/// bound of its own) and succeeds; `xsub` extracts a subtitle track
/// (`extract-subtitle-track`, a bounded host wait) and answers with its
/// error, if any. The web path `/xsub` does the same and answers 403 for an
/// error.
fn host_caller_wat() -> String {
    let prelude = r#"
  (type $host-interface (instance
    (type $get-state (func (param "key" string) (result (option (list u8)))))
    (export "get-state" (func (type $get-state)))
    (type $extract (func (param "item-id" string) (param "stream-index" u32) (result (result (list u8) (error string)))))
    (export "extract-subtitle-track" (func (type $extract)))
  ))
  (import "ferrofin:plugin/host@0.6.0" (instance $host (type $host-interface)))
  (alias export $host "get-state" (func $get-state))
  (alias export $host "extract-subtitle-track" (func $extract))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 32768))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $ret i32)
      (local.set $ret (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (local.get 3)))
      (local.get $ret)))
  (core instance $mem (instantiate $mem))
  (core func $get-state (canon lower (func $get-state) (memory (core memory $mem "memory")) (realloc (core func $mem "realloc")) string-encoding=utf8))
  (core func $extract (canon lower (func $extract) (memory (core memory $mem "memory")) (realloc (core func $mem "realloc")) string-encoding=utf8))
  (core instance $host-lowered (export "get-state" (func $get-state)) (export "extract" (func $extract)))
"#;
    let imports = r#"(core module $m
    (import "host" "get-state" (func $get-state (param i32 i32 i32)))
    (import "host" "extract" (func $extract (param i32 i32 i32 i32)))"#;
    let tasks = r#";; 'h'old: read state key "k", then ok
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 104))
        (then
          (call $get-state (i32.const 2112) (i32.const 1) (i32.const 2176))
          (i32.store (i32.const 768) (i32.const 0))
          (i32.store (i32.const 772) (i32.const 0))
          (i32.store (i32.const 776) (i32.const 0))
          (return (i32.const 768))))
      ;; 'x'sub: extract stream 0 of the canned movie; its result tag and
      ;; error string become the task's
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 120))
        (then
          (call $extract (i32.const 2048) (i32.const 36) (i32.const 0) (i32.const 2176))
          (i32.store (i32.const 768) (i32.load8_u (i32.const 2176)))
          (i32.store (i32.const 772) (i32.load (i32.const 2180)))
          (i32.store (i32.const 776) (i32.load (i32.const 2184)))
          (return (i32.const 768))))
      ;; len-4 ids dispatch on the first byte"#;
    FIXTURE_WAT
        .replace(
            "(memory (export \"memory\") 1)",
            "(import \"mem\" \"memory\" (memory 1)) (export \"memory\" (memory 0))
    (data (i32.const 2048) \"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01\")
    (data (i32.const 2112) \"k\")",
        )
        .replace("(core module $m", imports)
        .replace(";; len-4 ids dispatch on the first byte", tasks)
        .replace(
            "(i32.store (i32.const 1088) (i32.const 200))",
            "(i32.store (i32.const 1088) (i32.const 200))
      (if (i32.eq (i32.load8_u (i32.add (local.get 2) (i32.const 1))) (i32.const 120))
        (then
          (call $extract (i32.const 2048) (i32.const 36) (i32.const 0) (i32.const 2176))
          (if (i32.load8_u (i32.const 2176))
            (then (i32.store (i32.const 1088) (i32.const 403))))))",
        )
        .replace(
            "(core instance $i (instantiate $m))",
            "(core instance $i (instantiate $m (with \"mem\" (instance $mem)) (with \"host\" (instance $host-lowered))))",
        )
        .replace("(component", &format!("(component{prelude}"))
}

/// Makes `path` a FIFO no one writes to: opening it to read blocks until a
/// writer opens it, and reading it blocks while no bytes are written, a host
/// wait with no bound of its own.
#[cfg(unix)]
fn fifo(path: &std::path::Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo runs");
    assert!(status.success(), "mkfifo {}", path.display());
}

/// The fixture's state file, where `get-state` reads.
fn fixture_state_file(dir: &std::path::Path) -> PathBuf {
    dir.join("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff.state.json")
}

/// gl-600: a host wait with a bound of its own (here the analysis permit,
/// which nothing frees) is cut at the call's deadline. The guest's epoch
/// deadline has passed by then, so the call fails as an overrun: one breaker
/// failure, never a lost call, and the plugin stays healthy.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_wait_cut_at_the_deadline_fails_the_call_as_an_overrun() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "caller", &host_caller_wat());
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(host.plugins().len(), 1, "the caller fixture must load");
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        lyrics: Arc::new(common::StubLyrics::default()),
        subtitles: Arc::new(common::StubSubtitles::default()),
        collections: Arc::new(common::StubCollections::default()),
        media_streams: Arc::new(common::StubStreams),
        extractor: Arc::new(common::StubExtractor::default()),
        // No analysis permit is ever free.
        analysis: Arc::new(tokio::sync::Semaphore::new(0)),
        users: Arc::new(common::StubUsers),
        user_data: Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: Arc::new(common::StubTv),
        handle: tokio::runtime::Handle::current(),
        library: Arc::new(common::OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: Arc::new(common::RecordingSegments::default()),
        plugins: manager(),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let plugin = &host.plugins()[0];

    let started = std::time::Instant::now();
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        plugin.run_task_for_test("xsub".to_owned()),
    )
    .await
    .expect("the permit wait outlived the call deadline")
    .unwrap_err();
    // The guest is interrupted at its next check; only a late epoch ticker
    // lets it return the host's error first.
    assert!(
        err.contains("wasm trap: interrupt") || err == ferrofin_wasm::capabilities::OUT_OF_TIME,
        "{err}"
    );
    // Well before the 1 s deadline + 2 s grace that would lose the call.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
    plugin.run_task_for_test("ok".to_owned()).await.unwrap();
}

/// gl-600: a call stuck in a host function with no bound of its own is lost
/// at its deadline plus the grace: its caller and the call queued behind it
/// fail, the plugin is disabled until restart, and its thread is abandoned.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_call_stuck_in_a_host_function_is_lost_and_disables_the_plugin() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "caller", &host_caller_wat());
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin = Arc::clone(&host.plugins()[0]);
    let state = fixture_state_file(dir.path());
    fifo(&state);
    let bound = std::time::Duration::from_secs(10);

    let started = std::time::Instant::now();
    let stuck = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.run_task_for_test("hold".to_owned()).await }
    });
    // The others start only once the stuck call holds the plugin's thread:
    // opening the FIFO to write waits for its open to read. Its read then
    // waits for bytes no one writes, as long as this end stays open, so it
    // is kept to the end. A plain thread, not spawn_blocking: if the call
    // never opens it, the test fails rather than wait on the pool's shutdown.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::fs::OpenOptions::new().write(true).open(state));
    });
    let _writer = tokio::time::timeout(bound, rx)
        .await
        .expect("the stuck call never reached its host function")
        .unwrap()
        .unwrap();
    // Queued behind the stuck call; it must not wait forever either.
    let queued = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move { plugin.run_task_for_test("ok".to_owned()).await }
    });
    // A web request takes a slot without waiting for room, then waits too.
    let web = tokio::spawn({
        let plugin = Arc::clone(&plugin);
        async move {
            plugin
                .handle_request_for_test(ferrofin_wasm::bindings::types::PluginRequest {
                    method: "GET".to_owned(),
                    path: "/ping".to_owned(),
                    query: String::new(),
                    headers: vec![],
                    body: None,
                    user_id: None,
                    is_admin: false,
                    is_authenticated: false,
                })
                .await
        }
    });
    let err = tokio::time::timeout(bound, stuck)
        .await
        .expect("the stuck call was never declared lost")
        .unwrap()
        .unwrap_err();
    // 1 s deadline + 2 s grace, timed from when the call started running.
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(3),
        "lost before deadline + grace: {:?}",
        started.elapsed()
    );
    assert!(
        err.contains("deadline plus the 2 s grace"),
        "unexpected error: {err}"
    );
    let err = tokio::time::timeout(bound, queued)
        .await
        .expect("the queued call waited on the stuck thread")
        .unwrap()
        .unwrap_err();
    assert!(err.contains("disabled until restart"), "{err}");
    let err = tokio::time::timeout(bound, web)
        .await
        .expect("the web request waited on the stuck thread")
        .unwrap()
        .unwrap_err();
    assert!(err.contains("disabled until restart"), "{err}");

    // Disabled until restart: the next call fails at once.
    let again = std::time::Instant::now();
    let err = plugin.run_task_for_test("ok".to_owned()).await.unwrap_err();
    assert!(err.contains("disabled until restart"), "{err}");
    assert!(again.elapsed() < std::time::Duration::from_secs(1));
}

/// gl-600: the watch times a call from when it starts running, not from when
/// it was queued: calls each well inside their budget, queued behind one
/// another for longer than deadline plus grace, all succeed.
#[tokio::test(flavor = "multi_thread")]
async fn queued_calls_are_timed_from_when_they_start_running() {
    let dir = tempfile::tempdir().unwrap();
    // `nap!` sleeps 900 ms on a WASI clock, inside a 2 s budget.
    let wat = clock_sleeper_wat().replace("(i64.const 10000000)", "(i64.const 900000000)");
    write_fixture(dir.path(), "napper", &wat);
    let settings = WasmSettings {
        call_timeout_secs: 2,
        ..tight_settings()
    };
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &settings)
    })
    .await
    .unwrap()
    .unwrap();
    let plugin = Arc::clone(&host.plugins()[0]);

    // Six naps: the last is queued about 4.5 s, past the 4 s deadline + grace.
    let mut naps = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let plugin = Arc::clone(&plugin);
        naps.spawn(async move { plugin.run_task_for_test("nap!".to_owned()).await });
    }
    while let Some(outcome) = naps.join_next().await {
        outcome.unwrap().unwrap();
    }
    plugin.run_task_for_test("ok".to_owned()).await.unwrap();
}

/// gl-2005: a stopped task does not wait for a call queued behind another,
/// and a queued call nobody waits for never reaches the guest.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_call_whose_task_was_stopped_is_not_made() {
    let dir = tempfile::tempdir().unwrap();
    // `nap!` sleeps 900 ms on a WASI clock.
    let wat = clock_sleeper_wat().replace("(i64.const 10000000)", "(i64.const 900000000)");
    write_fixture(dir.path(), "napper", &wat);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin = Arc::clone(&host.plugins()[0]);
    let task = Arc::clone(&host.scheduled_tasks(&manager())[0]);
    let moment = std::time::Duration::from_millis(20);
    let started = std::time::Instant::now();
    let running = plugin.run_task_for_test("nap!".to_owned());
    tokio::pin!(running);
    let waited = tokio::time::timeout(moment, &mut running).await;
    assert!(waited.is_err(), "the first nap runs");

    let progress = ferrofin_core::TaskProgress::default();
    let stop = async {
        tokio::time::sleep(moment).await;
        progress.cancel_token().cancel();
    };
    let (stopped, ()) = tokio::join!(task.execute(&progress), stop);
    stopped.expect("not the error its guest call answers with");
    assert!(progress.was_stopped());

    // Each queued, then dropped: five naps would take 4.5 s.
    for _ in 0..5 {
        let nap = plugin.run_task_for_test("nap!".to_owned());
        let waited = tokio::time::timeout(moment, nap).await;
        assert!(waited.is_err(), "the nap was queued behind the running one");
    }
    running.await.unwrap();
    plugin.run_task_for_test("ok".to_owned()).await.unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed < std::time::Duration::from_secs(3), "{elapsed:?}");
}

/// gl-600: boot loads each plugin under the watch, so a guest stuck in a
/// host function while loading is skipped instead of holding up boot.
#[cfg(unix)]
#[test]
fn a_plugin_stuck_in_a_host_function_while_loading_is_skipped() {
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    let wat = host_caller_wat().replace(
        "(func (export \"default-config\") (result i32)",
        "(func (export \"default-config\") (result i32)
      (call $get-state (i32.const 2112) (i32.const 1) (i32.const 2176))",
    );
    write_fixture(dir.path(), "caller", &wat);
    fifo(&fixture_state_file(dir.path()));
    // A plain thread, not spawn_blocking: if load hangs, the test must fail
    // rather than wait on the blocking pool's shutdown forever.
    let (tx, rx) = std::sync::mpsc::channel();
    let path = dir.path().to_path_buf();
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(WasmPluginHost::load(&path, &tight_settings()));
    });
    let host = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("boot waited on a plugin stuck in a host function")
        .unwrap();
    assert!(
        host.plugins().is_empty(),
        "the stuck plugin must be skipped"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(3),
        "skipped before deadline + grace: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn metadata_lookup_flows_through_the_adapter_and_caches_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "hello", FIXTURE_WAT);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();

    let providers = host.metadata_providers();
    assert_eq!(providers.len(), 1);
    let lookup = ferrofin_traits::providers::DynamicMetadataLookup {
        kind: "Movie".to_owned(),
        name: "Anything".to_owned(),
        ..Default::default()
    };

    // Unarmed collaborators: inert, not an error.
    assert!(!providers[0].is_enabled().await);
    assert!(providers[0].lookup(&lookup).await.unwrap().is_none());

    // Armed: the fixture's metadata-lookup answers ok(none); the second call
    // takes the (enabled, config) gate from the cache.
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        lyrics: std::sync::Arc::new(common::StubLyrics::default()),
        subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
        collections: std::sync::Arc::new(common::StubCollections::default()),

        media_streams: std::sync::Arc::new(common::StubStreams),
        extractor: std::sync::Arc::new(common::StubExtractor::default()),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

        users: std::sync::Arc::new(common::StubUsers),
        user_data: std::sync::Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: std::sync::Arc::new(common::StubTv),
        handle: tokio::runtime::Handle::current(),
        library: std::sync::Arc::new(common::OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: std::sync::Arc::new(common::RecordingSegments::default()),
        plugins: manager(),
        ..common::armed(tokio::runtime::Handle::current())
    });
    assert!(providers[0].is_enabled().await);
    assert!(providers[0].lookup(&lookup).await.unwrap().is_none());
    assert!(providers[0].lookup(&lookup).await.unwrap().is_none());

    // remote-images rides the same gate: the fixture answers ok([]) so no
    // slot is filled, but the call proves the full adapter → guest path.
    let wanted = [ferrofin_model::entities::ImageType::Primary];
    let contributed = providers[0].images(&lookup, &wanted).await.unwrap();
    assert!(contributed.is_empty(), "{contributed:?}");
    // An empty wanted list short-circuits without a guest call.
    let contributed = providers[0].images(&lookup, &[]).await.unwrap();
    assert!(contributed.is_empty(), "{contributed:?}");
}

#[test]
fn settings_resolve_applies_defaults_and_ignores_zero() {
    let s = WasmSettings::resolve(None, None, None, None);
    assert_eq!(s.call_timeout_secs, 30);
    assert_eq!(s.call_grace_secs, 10);
    assert_eq!(s.memory_limit_mb, 128);
    assert_eq!(s.event_queue_capacity, 256);

    let s = WasmSettings::resolve(Some(0), Some(64), Some(16), Some("*, some-uuid"));
    assert_eq!(s.call_timeout_secs, 30, "zero timeout is treated as unset");
    assert_eq!(s.memory_limit_mb, 64);
    assert_eq!(s.event_queue_capacity, 16);
    assert!(
        s.allows_private_http(uuid::Uuid::from_u128(1)),
        "wildcard grants any plugin"
    );

    let s = WasmSettings::resolve(
        None,
        None,
        None,
        Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff"),
    );
    assert!(s.allows_private_http("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff".parse().unwrap()));
    assert!(
        !s.allows_private_http(uuid::Uuid::from_u128(2)),
        "others stay denied"
    );
    assert!(
        !WasmSettings::resolve(None, None, None, None)
            .allows_private_http(uuid::Uuid::from_u128(2)),
        "default denies everyone"
    );
}

/// `<plugin id>=<destination>` lists one private destination for one plugin,
/// and grants nothing else to it or to any other.
#[test]
fn a_listed_destination_belongs_to_its_plugin() {
    let one: uuid::Uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff".parse().unwrap();
    let (two, three) = (uuid::Uuid::from_u128(2), uuid::Uuid::from_u128(3));
    let (server, nas): (std::net::IpAddr, std::net::IpAddr) =
        ("192.168.1.20".parse().unwrap(), "10.0.0.5".parse().unwrap());
    let s = WasmSettings::resolve(
        None,
        None,
        None,
        Some(&format!(
            "{one}=192.168.1.20, {} = nas.lan ,{two}=10.0.0.0/8,{three}",
            one.simple()
        )),
    );
    assert!(!s.allows_private_http(one) && !s.allows_private_http(two));
    assert!(s.allows_private_http(three), "an id alone still allows all");

    let listed = s.private_destinations(one);
    assert!(listed.allows("anything", server) && listed.allows("nas.lan", nas));
    assert!(
        !listed.allows("router.lan", nas),
        "listed for another plugin"
    );
    let listed = s.private_destinations(two);
    assert!(listed.allows("x", nas) && !listed.allows("x", server));
    assert!(s.private_destinations(three).is_empty());
}

/// A malformed entry allows nothing and is reported with the reason; the
/// others apply.
#[rstest::rstest]
#[case::not_an_id("some-uuid", "plugin id")]
#[case::every_plugin_for_one_destination("*=192.168.1.20", "plugin id")]
#[case::no_plugin("=192.168.1.20", "plugin id")]
#[case::a_destination_alone("192.168.1.20", "plugin id")]
#[case::no_destination("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff=", "no destination")]
#[case::a_port("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff=nas.lan:8080", "no port")]
#[case::every_destination("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff=*", "id alone")]
#[case::a_wildcard("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff=*.lan", "wildcard")]
fn a_malformed_private_http_entry_is_reported_and_allows_nothing(
    #[case] entry: &str,
    #[case] reason: &str,
) {
    let id: uuid::Uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff".parse().unwrap();
    let refused = ferrofin_wasm::refused_private_http_entries(entry);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].0, entry);
    assert!(refused[0].1.contains(reason), "{}", refused[0].1);
    let s = WasmSettings::resolve(None, None, None, Some(entry));
    assert!(!s.allows_private_http(id) && s.private_destinations(id).is_empty());

    let with_good_ones = format!("*, {id}, {entry}, {id}=nas.lan, {id}=10.0.0.0/8");
    assert_eq!(
        ferrofin_wasm::refused_private_http_entries(&with_good_ones),
        refused,
        "only the malformed entry is reported"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_request_answers_traps_and_trips_the_breaker() {
    use ferrofin_wasm::bindings::types::PluginRequest;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fixture.wasm"),
        wat::parse_str(ferrofin_wasm::TEST_FIXTURE_WAT).unwrap(),
    )
    .unwrap();
    // load() builds a blocking HTTP client — off the async workers.
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::WasmPluginHost::load(
            &load_dir,
            &ferrofin_wasm::WasmSettings::resolve(Some(2), None, None, None),
        )
    })
    .await
    .unwrap()
    .unwrap();
    let plugin = &host.plugins()[0];
    let request = |path: &str| PluginRequest {
        method: "GET".to_owned(),
        path: path.to_owned(),
        query: String::new(),
        headers: vec![],
        body: None,
        user_id: None,
        is_admin: false,
        is_authenticated: false,
    };

    // Happy path: the guest's response comes back whole.
    let response = plugin
        .handle_request_for_test(request("/ping"))
        .await
        .expect("guest answers");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"pong");

    // A trapping path fails that call, the instance rebuilds…
    for _ in 0..2 {
        let err = plugin
            .handle_request_for_test(request("/boom"))
            .await
            .unwrap_err();
        assert!(err.contains("plugin call failed"), "{err}");
        // …and a good call still works between traps (fresh instance).
        assert!(plugin.handle_request_for_test(request("/ok")).await.is_ok());
    }
    // Three consecutive traps trip the breaker for good.
    for _ in 0..3 {
        let _ = plugin.handle_request_for_test(request("/boom")).await;
    }
    let err = plugin
        .handle_request_for_test(request("/ping"))
        .await
        .unwrap_err();
    assert!(err.contains("disabled until restart"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatcher_routes_by_id_and_gates_on_enabled() {
    use ferrofin_traits::plugins::{PluginRequestHandler as _, PluginWebRequest};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fixture.wasm"),
        wat::parse_str(ferrofin_wasm::TEST_FIXTURE_WAT).unwrap(),
    )
    .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::WasmPluginHost::load(
            &load_dir,
            &ferrofin_wasm::WasmSettings::resolve(None, None, None, None),
        )
    })
    .await
    .unwrap()
    .unwrap();
    let plugin_id = host.plugins()[0].descriptor.id;
    let dispatcher = ferrofin_wasm::WasmRequestDispatcher::new(
        &host,
        std::sync::Arc::new(common::EnabledStub(b"{}".to_vec())),
    );
    let request = PluginWebRequest {
        method: "GET".to_owned(),
        path: "/ping".to_owned(),
        query: String::new(),
        headers: vec![],
        body: None,
        user_id: None,
        is_admin: false,
        is_authenticated: false,
    };
    // Known + enabled → the guest's response.
    let reply = dispatcher
        .handle(plugin_id, request.clone())
        .await
        .expect("dispatch")
        .expect("known plugin");
    assert_eq!(reply.status, 200);
    // Unknown id → None (the transport 404s) without touching a guest.
    assert!(
        dispatcher
            .handle(uuid::Uuid::from_u128(0xbeef), request)
            .await
            .expect("dispatch")
            .is_none()
    );
}

/// How long the back-pressure tests give a spawned call to reach the runtime
/// thread, or its queue slot, before probing.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(200);

/// What "at once" means for a turned-away web request: well inside the 2 s
/// deadline that a waiting request would sit out.
const AT_ONCE: std::time::Duration = std::time::Duration::from_millis(500);

/// The fixture loaded with a 2 s deadline and a queue of four commands (so
/// web requests get two slots), and a dispatcher over it.
async fn backpressure_host(
    dir: &std::path::Path,
) -> (WasmPluginHost, Arc<ferrofin_wasm::WasmRequestDispatcher>) {
    write_fixture(dir, "hello", FIXTURE_WAT);
    let settings = WasmSettings {
        call_timeout_secs: 2,
        event_queue_capacity: 4,
        ..tight_settings()
    };
    let host = tokio::task::spawn_blocking({
        let dir = dir.to_path_buf();
        move || WasmPluginHost::load(&dir, &settings)
    })
    .await
    .unwrap()
    .unwrap();
    let dispatcher = Arc::new(ferrofin_wasm::WasmRequestDispatcher::new(
        &host,
        Arc::new(common::EnabledStub(b"{}".to_vec())),
    ));
    (host, dispatcher)
}

/// An anonymous `GET` of `path` in the plugin's URL space.
fn web_get(path: &str) -> ferrofin_traits::plugins::PluginWebRequest {
    ferrofin_traits::plugins::PluginWebRequest {
        method: "GET".to_owned(),
        path: path.to_owned(),
        query: String::new(),
        headers: vec![],
        body: None,
        user_id: None,
        is_admin: false,
        is_authenticated: false,
    }
}

/// [`web_get`] by a signed-in user.
fn signed_in_get(path: &str) -> ferrofin_traits::plugins::PluginWebRequest {
    ferrofin_traits::plugins::PluginWebRequest {
        is_authenticated: true,
        ..web_get(path)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_plugin_queue_turns_a_web_request_away_at_once() {
    use ferrofin_traits::plugins::PluginRequestHandler as _;
    let dir = tempfile::tempdir().unwrap();
    let (host, dispatcher) = backpressure_host(dir.path()).await;
    let plugin = Arc::clone(&host.plugins()[0]);
    let plugin_id = plugin.descriptor.id;

    // The runtime thread spins on `loop` until its deadline...
    let spinning = {
        let plugin = Arc::clone(&plugin);
        tokio::spawn(async move { plugin.run_task_for_test("loop".to_owned()).await })
    };
    tokio::time::sleep(SETTLE).await;
    // ...while four task runs fill the whole queue behind it.
    let queued: Vec<_> = Vec::from_fn(4, |_| {
        let plugin = Arc::clone(&plugin);
        tokio::spawn(async move { plugin.run_task_for_test("ok".to_owned()).await })
    });
    tokio::time::sleep(SETTLE).await;

    // A web request finds no room and is answered at once, not parked.
    let answer = tokio::time::timeout(AT_ONCE, dispatcher.handle(plugin_id, web_get("/ping")))
        .await
        .expect("the web request waited for queue room instead of failing fast");
    assert!(
        matches!(answer, Err(ServiceError::Unavailable(_))),
        "{answer:?}"
    );

    // The task runs keep their place, and all run once the loop is cut off.
    assert!(
        spinning.await.unwrap().is_err(),
        "the loop hits its deadline"
    );
    for run in queued {
        run.await.unwrap().expect("a queued task run still runs");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn web_requests_hold_at_most_half_the_plugin_queue() {
    use ferrofin_traits::plugins::PluginRequestHandler as _;
    let dir = tempfile::tempdir().unwrap();
    let (host, dispatcher) = backpressure_host(dir.path()).await;
    let plugin_id = host.plugins()[0].descriptor.id;
    let send = |path: &'static str| {
        let dispatcher = Arc::clone(&dispatcher);
        tokio::spawn(async move { dispatcher.handle(plugin_id, signed_in_get(path)).await })
    };

    // One web request spins on the runtime thread and a second queues
    // behind it: together they hold both web slots (half the queue of four).
    let spinning = send("/spin");
    tokio::time::sleep(SETTLE).await;
    let waiting = send("/ping");
    tokio::time::sleep(SETTLE).await;

    // A third is turned away at once, though the queue still has room: that
    // room stays for scans, tasks and events.
    let answer = tokio::time::timeout(
        AT_ONCE,
        dispatcher.handle(plugin_id, signed_in_get("/ping")),
    )
    .await
    .expect("the third web request was queued instead of turned away");
    assert!(
        matches!(answer, Err(ServiceError::Unavailable(_))),
        "{answer:?}"
    );

    // The spin is cut off at its deadline, the queued request is answered,
    // and the slots come back: the next request goes through.
    assert!(
        spinning.await.unwrap().is_err(),
        "the spin hits its deadline"
    );
    let queued = waiting
        .await
        .unwrap()
        .expect("dispatch")
        .expect("known plugin");
    assert_eq!(queued.status, 200);
    let reply = dispatcher
        .handle(plugin_id, signed_in_get("/ping"))
        .await
        .expect("the web slots were released")
        .expect("known plugin");
    assert_eq!(reply.status, 200);
}

/// Anonymous requests may hold only half of the web slots (one of the two
/// here), so however many come, a signed-in user's request is still taken.
#[tokio::test(flavor = "multi_thread")]
async fn anonymous_requests_leave_web_slots_to_signed_in_users() {
    use ferrofin_traits::plugins::PluginRequestHandler as _;
    let dir = tempfile::tempdir().unwrap();
    let (host, dispatcher) = backpressure_host(dir.path()).await;
    let plugin_id = host.plugins()[0].descriptor.id;
    let send = |request| {
        let dispatcher = Arc::clone(&dispatcher);
        tokio::spawn(async move { dispatcher.handle(plugin_id, request).await })
    };

    let spinning = send(web_get("/spin"));
    tokio::time::sleep(SETTLE).await;
    let answer = tokio::time::timeout(AT_ONCE, dispatcher.handle(plugin_id, web_get("/ping")))
        .await
        .expect("a second anonymous request was queued instead of turned away");
    assert!(
        matches!(answer, Err(ServiceError::Unavailable(_))),
        "{answer:?}"
    );
    let signed_in = send(signed_in_get("/ping"));
    tokio::time::sleep(SETTLE).await;
    // An anonymous request counts among the web slots too: with it and the
    // signed-in one, both are taken.
    let third = tokio::time::timeout(
        AT_ONCE,
        dispatcher.handle(plugin_id, signed_in_get("/ping")),
    )
    .await
    .expect("a request past the web slots was queued instead of turned away");
    assert!(
        matches!(third, Err(ServiceError::Unavailable(_))),
        "{third:?}"
    );

    assert!(
        spinning.await.unwrap().is_err(),
        "the spin hits its deadline"
    );
    for (who, answer) in [
        ("signed in", signed_in.await.unwrap()),
        (
            "anonymous, its slot back",
            dispatcher.handle(plugin_id, web_get("/ping")).await,
        ),
    ] {
        let reply = answer.expect(who).expect("known plugin");
        assert_eq!(reply.status, 200, "{who}");
    }
}

/// A web request reaches the library as whoever sent it, whatever ran before
/// it: a call that answered, trapped or ran out of time leaves nothing of its
/// caller behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_web_request_reaches_the_library_as_its_own_caller() {
    use ferrofin_traits::plugins::{PluginRequestHandler as _, PluginWebRequest};
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "caller", &host_caller_wat());
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();
    host.set_runtime_collaborators(common::armed(tokio::runtime::Handle::current()));
    let dispatcher = ferrofin_wasm::WasmRequestDispatcher::new(
        &host,
        Arc::new(common::EnabledStub(b"{}".to_vec())),
    );
    let plugin = &host.plugins()[0];
    let status = async |request: PluginWebRequest| {
        let reply = dispatcher.handle(plugin.descriptor.id, request).await;
        reply.map(|reply| reply.expect("known plugin").status).ok()
    };
    let administrator = |path| PluginWebRequest {
        is_admin: true,
        ..signed_in_get(path)
    };
    let user = |path| PluginWebRequest {
        user_id: Some(uuid::Uuid::from_u128(1)),
        ..signed_in_get(path)
    };

    for before in ["/xsub", "/boom", "/spin"] {
        let answered = status(administrator(before)).await;
        assert_eq!(answered, (before == "/xsub").then_some(200), "{before}");
        assert_eq!(status(web_get("/xsub")).await, Some(403), "after {before}");
        assert_eq!(status(user("/xsub")).await, Some(200), "after {before}");
    }
    plugin.run_task_for_test("xsub".to_owned()).await.unwrap();
    assert_eq!(status(web_get("/xsub")).await, Some(403), "after a task");
    // Signed in, but neither an administrator nor a user: nobody.
    assert_eq!(status(signed_in_get("/xsub")).await, Some(403));
    // What an anonymous caller claims counts for nothing.
    let claims = PluginWebRequest {
        is_authenticated: false,
        ..administrator("/xsub")
    };
    assert_eq!(status(claims).await, Some(403));
}

/// A running plugin that did not declare what a host function needs gets the
/// refusal as that function's answer, before and after the host had to start
/// it afresh; one built for 0.5.0, which could not declare it, gets the work.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_is_held_to_its_declared_access() {
    let declared = ["library-background", "web-scripts"];
    let current = common::declaring(&host_caller_wat(), &declared);
    let older = common::with_0_5_types(&current)
        .replace("host@0.6.0", "host@0.5.0")
        .replace(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeffff",
            "11111111-1111-1111-1111-111111111111",
        );
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "a", &current);
    write_fixture(dir.path(), "b", &older);
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &tight_settings())
    })
    .await
    .unwrap()
    .unwrap();
    host.set_runtime_collaborators(common::armed(tokio::runtime::Handle::current()));
    let [current, older] = host.plugins() else {
        panic!("both plugins must load");
    };

    let refusal = "extract-subtitle-track needs the access group `media-content`, which this \
                   plugin does not declare";
    for _ in 0..2 {
        let answer = current.run_task_for_test("xsub".to_owned()).await;
        assert_eq!(answer, Err(refusal.to_owned()));
        let trapped = current.run_task_for_test("trap".to_owned()).await;
        assert!(trapped.is_err());
    }
    assert_eq!(older.run_task_for_test("xsub".to_owned()).await, Ok(()));
}

/// Each item of the plugin's scan targets is offered once, undated ones too,
/// and the record of what was offered is the host's, in the database: nothing
/// goes to the plugin's state file.
#[tokio::test(flavor = "multi_thread")]
async fn analysis_driver_offers_each_item_once() {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "analyzer", &counting_analyzer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    let movie = uuid::Uuid::new_v4();
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[dated_movie(movie, &dir.path().join("movie.mkv"), None)])
        .await
        .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin_id = host.plugins()[0].descriptor.id;
    host.set_runtime_collaborators(analysis_collaborators(db_library(&db)));
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    // The fixture declares scan-targets ["Movie"], so the driver exists.
    let task = host
        .analysis_task(&plugins, offered_store(&db))
        .expect("fixture is an analyzer");
    let progress = ferrofin_core::TaskProgress::default();
    task.execute(&progress).await.expect("first pass");
    assert_eq!(offers(&host).await, 1);
    assert_eq!(offered_to(&db, plugin_id).await, [movie]);

    task.execute(&progress).await.expect("second pass");
    assert_eq!(offers(&host).await, 1, "offered once");
    let state = dir.path().join(format!("{plugin_id}.state.json"));
    assert!(!state.exists(), "nothing written to the plugin's state");
}

#[tokio::test(flavor = "multi_thread")]
async fn analysis_driver_skips_disabled_plugins() {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "analyzer", &counting_analyzer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[dated_movie(
            uuid::Uuid::new_v4(),
            &dir.path().join("movie.mkv"),
            Some(10),
        )])
        .await
        .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin_id = host.plugins()[0].descriptor.id;
    let disabled: Arc<dyn PluginManager> = Arc::new(common::DisabledStub(b"{}".to_vec()));
    let mut collaborators = analysis_collaborators(db_library(&db));
    collaborators.plugins = disabled.clone();
    host.set_runtime_collaborators(collaborators);
    let task = host
        .analysis_task(&disabled, offered_store(&db))
        .expect("analyzer exists");
    task.execute(&ferrofin_core::TaskProgress::default())
        .await
        .expect("pass succeeds");
    // Nor is its metadata source a fetcher the library options offer.
    assert!(!host.metadata_providers()[0].is_enabled().await);
    // Disabled plugin: never offered, so nothing recorded either.
    assert_eq!(offers(&host).await, 0);
    assert_eq!(offered_to(&db, plugin_id).await, Vec::<uuid::Uuid>::new());
}

/// An item whose library turns the plugin's segments off is not offered, nor
/// recorded, while another library's is: it is offered, once, when its
/// library allows the plugin.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn a_library_disabled_analyzer_item_is_offered_once_its_library_allows_it() {
    use ferrofin_traits::library::{LibraryManager, VirtualFolderManager};
    use ferrofin_traits::media_segments::MediaSegmentManager;
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    // Count actual guest analysis calls through the fixture's existing `count` export.
    let wat = FIXTURE_WAT.replace("(func (export \"scan-media\") (param i32) (result i32)",
        "(func (export \"scan-media\") (param i32) (result i32) (global.set $events (i32.add (global.get $events) (i32.const 1)))");
    write_fixture(dir.path(), "analyzer", &wat);
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let name = host.plugins()[0].descriptor.name.clone();
    let plugin_id = host.plugins()[0].descriptor.id;
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    let db = ferrofin_db::test_support::test_db().await;
    let persistence = Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
        db.clone(),
    ));
    let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
        Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
    let library: Arc<dyn LibraryManager> = Arc::new(ferrofin_core::FerrofinLibraryManager::new(
        Arc::new(ferrofin_core::FerrofinItemRepository::new(
            db.clone(),
            lookup,
        )),
        Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
        persistence.clone(),
        Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
    ));
    let blocked = uuid::Uuid::new_v4();
    let allowed = uuid::Uuid::new_v4();
    let blocked_path = dir.path().join("blocked");
    let allowed_path = dir.path().join("allowed");
    std::fs::create_dir_all(&blocked_path).unwrap();
    std::fs::create_dir_all(&allowed_path).unwrap();
    let row = |id: uuid::Uuid, root: &std::path::Path, date| {
        ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: ferrofin_core::item_type_lookup::stored_type_name(
                ferrofin_model::data::BaseItemKind::Movie,
            )
            .unwrap()
            .to_owned(),
            path: Some(root.join("movie.mkv").to_string_lossy().into_owned()),
            date_created: chrono::DateTime::from_timestamp_micros(date),
            ..Default::default()
        }
    };
    persistence
        .save_items(&[
            row(blocked, &blocked_path, 10),
            row(allowed, &allowed_path, 20),
        ])
        .await
        .unwrap();
    let folders = Arc::new(ferrofin_core::FerrofinVirtualFolderManager::new(
        dir.path().join("views"),
    ));
    let mut options = ferrofin_model::configuration::LibraryOptions {
        path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
            path: blocked_path.to_string_lossy().into_owned(),
        }],
        disabled_media_segment_providers: vec![name.to_uppercase()],
        ..Default::default()
    };
    folders
        .add_virtual_folder("Blocked", None, &options)
        .await
        .unwrap();
    folders
        .add_virtual_folder(
            "Allowed",
            None,
            &ferrofin_model::configuration::LibraryOptions {
                path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
                    path: allowed_path.to_string_lossy().into_owned(),
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let offered = offered_store(&db);
    let records = db.clone();
    let manager = Arc::new(
        ferrofin_core::FerrofinMediaSegmentManager::new(db, library.clone())
            .with_virtual_folders(folders.clone()),
    );
    ferrofin_traits::media_segments::MediaSegmentProvider::cache_segments(
        &ferrofin_core::CachedMediaSegmentProvider::new(
            name.clone(),
            plugin_id,
            plugins.clone(),
            vec![ferrofin_model::data::BaseItemKind::Movie],
            dir.path().join(format!("{plugin_id}.segments")),
        ),
        blocked,
        &[],
    )
    .await
    .unwrap();
    for provider in host.media_segment_providers(&plugins) {
        manager.register_segment_provider(provider);
    }
    assert_eq!(manager.registered_segment_providers()[0].name, name);
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        handle: tokio::runtime::Handle::current(),
        library,
        media_segments: manager,
        plugins: plugins.clone(),
        lyrics: Arc::new(common::StubLyrics::default()),
        subtitles: Arc::new(common::StubSubtitles::default()),
        collections: Arc::new(common::StubCollections::default()),
        media_streams: Arc::new(common::StubStreams),
        extractor: Arc::new(common::StubExtractor::default()),
        analysis: Arc::new(tokio::sync::Semaphore::new(1)),
        users: Arc::new(common::StubUsers),
        user_data: Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: Arc::new(common::StubTv),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let task = host.analysis_task(&plugins, offered).unwrap();
    let progress = ferrofin_core::TaskProgress::default();
    task.execute(&progress).await.unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('1'), "{count}");
    assert_eq!(offered_to(&records, plugin_id).await, [allowed]);
    task.execute(&progress).await.unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('1'), "still off in its library: {count}");
    options.disabled_media_segment_providers.clear();
    folders
        .update_library_options("Blocked", &options)
        .await
        .unwrap();
    task.execute(&progress).await.unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('2'), "{count}");
    let mut both = vec![blocked, allowed];
    both.sort_unstable();
    assert_eq!(offered_to(&records, plugin_id).await, both);
    task.execute(&progress).await.unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('2'), "{count}");
}

/// The record of the analysis pass's offers, over `db`.
fn offered_store(
    db: &ferrofin_db::Database,
) -> Arc<dyn ferrofin_traits::plugins::PluginOfferedItemStore> {
    Arc::new(
        ferrofin_core::plugin_offered_item_repository::FerrofinPluginOfferedItemStore::new(
            db.clone(),
        ),
    )
}

/// The movies in `db` recorded as offered to `plugin`, sorted: every movie
/// but the ones the pass's own anti-join still returns.
async fn offered_to(db: &ferrofin_db::Database, plugin: uuid::Uuid) -> Vec<uuid::Uuid> {
    let library = db_library(db);
    let movies = |not_offered_to_plugin| ferrofin_traits::options::InternalItemsQuery {
        include_item_types: vec![ferrofin_model::data::BaseItemKind::Movie],
        not_offered_to_plugin,
        ..Default::default()
    };
    let not_offered = library.get_item_ids(&movies(Some(plugin))).await.unwrap();
    let mut ids: Vec<uuid::Uuid> = library
        .get_item_ids(&movies(None))
        .await
        .unwrap()
        .into_iter()
        .filter(|id| !not_offered.contains(id))
        .collect();
    ids.sort_unstable();
    ids
}

/// The analysis collaborators over `library`, every other seam stubbed.
fn analysis_collaborators(
    library: Arc<dyn ferrofin_traits::library::LibraryManager>,
) -> ferrofin_wasm::capabilities::Collaborators {
    ferrofin_wasm::capabilities::Collaborators {
        handle: tokio::runtime::Handle::current(),
        library,
        media_segments: Arc::new(common::RecordingSegments::default()),
        plugins: Arc::new(common::EnabledStub(b"{}".to_vec())),
        lyrics: Arc::new(common::StubLyrics::default()),
        subtitles: Arc::new(common::StubSubtitles::default()),
        collections: Arc::new(common::StubCollections::default()),
        media_streams: Arc::new(common::StubStreams),
        extractor: Arc::new(common::StubExtractor::default()),
        analysis: Arc::new(tokio::sync::Semaphore::new(1)),
        users: Arc::new(common::StubUsers),
        user_data: Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: Arc::new(common::StubTv),
        ..common::armed(tokio::runtime::Handle::current())
    }
}

/// `wat` with its `count` task reporting the offer count in three digits.
fn count_in_three_digits(wat: &str) -> String {
    let one_digit = concat!(
        "(i32.store8 (i32.const 300)\n",
        "            (i32.add (i32.const 48) (global.get $events)))\n",
        "          (i32.store (i32.const 768) (i32.const 1))\n",
        "          (i32.store (i32.const 772) (i32.const 300))\n",
        "          (i32.store (i32.const 776) (i32.const 1))",
    );
    assert!(wat.contains(one_digit), "the fixture's count task changed");
    wat.replace(
        one_digit,
        "(i32.store8 (i32.const 300) (i32.add (i32.const 48) (i32.div_u (global.get $events) (i32.const 100)))) \
         (i32.store8 (i32.const 301) (i32.add (i32.const 48) (i32.rem_u (i32.div_u (global.get $events) (i32.const 10)) (i32.const 10)))) \
         (i32.store8 (i32.const 302) (i32.add (i32.const 48) (i32.rem_u (global.get $events) (i32.const 10)))) \
         (i32.store (i32.const 768) (i32.const 1)) \
         (i32.store (i32.const 772) (i32.const 300)) \
         (i32.store (i32.const 776) (i32.const 3))",
    )
}

/// A breaker trip mid-pass must not burn the items the pass never reached:
/// they are offered after the restart (gl-70), and the ones it did offer are
/// not offered again. Items are saved newest first, so only a pass ordered by
/// DateCreated offers the three oldest (undated first) before the breaker
/// trips.
/// - 250 items span three pages.
/// - Undated items are offered like any other, once.
#[rstest::rstest]
#[case::dated(vec![Some(50), Some(40), Some(30), Some(20), Some(10)], 2)]
#[case::over_three_pages((1..=250).rev().map(Some).collect(), 247)]
#[case::undated(vec![Some(10), None, None, None, None], 2)]
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_analyzer_leaves_the_items_it_never_reached_for_after_the_restart(
    #[case] dates: Vec<Option<i64>>,
    #[case] offered_after_the_restart: u32,
) {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    let scan_media = "(func (export \"scan-media\") (param i32) (result i32)";
    // Every offer traps, so the third one trips the breaker.
    write_fixture(
        dir.path(),
        "analyzer",
        &FIXTURE_WAT.replace(scan_media, &format!("{scan_media} unreachable")),
    );
    let db = ferrofin_db::test_support::test_db().await;
    let movies: Vec<_> = dates
        .iter()
        .enumerate()
        .map(|(index, date)| {
            dated_movie(
                uuid::Uuid::new_v4(),
                &dir.path().join(format!("{index}.mkv")),
                *date,
            )
        })
        .collect();
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&movies)
        .await
        .unwrap();
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin_id = host.plugins()[0].descriptor.id;
    host.set_runtime_collaborators(analysis_collaborators(db_library(&db)));
    let progress = ferrofin_core::TaskProgress::default();
    let task = host.analysis_task(&plugins, offered_store(&db)).unwrap();
    task.execute(&progress)
        .await
        .expect("a dead plugin never fails the task");
    // The three it offered (they trapped) are recorded: the oldest three.
    let date_of = |id: &uuid::Uuid| {
        movies
            .iter()
            .find(|m| m.id == ferrofin_db::store::guid_to_db(*id))
            .unwrap()
            .date_created
    };
    let recorded = offered_to(&db, plugin_id).await;
    assert_eq!(recorded.len(), 3, "offered before the trip");
    let newest_recorded = recorded.iter().map(date_of).max().unwrap();
    assert!(
        movies
            .iter()
            .filter(|m| !recorded.contains(&uuid::Uuid::parse_str(&m.id).unwrap()))
            .all(|m| m.date_created >= newest_recorded),
        "the oldest first"
    );
    // Another pass before the restart offers nothing: the runtime is dead.
    task.execute(&progress).await.unwrap();
    assert_eq!(offered_to(&db, plugin_id).await, recorded);
    drop(task);
    drop(host);

    // The restart: the same plugin, now healthy and counting its offers.
    write_fixture(dir.path(), "analyzer", &counting_analyzer_wat());
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    host.set_runtime_collaborators(analysis_collaborators(db_library(&db)));
    host.analysis_task(&plugins, offered_store(&db))
        .unwrap()
        .execute(&progress)
        .await
        .unwrap();
    assert_eq!(
        offers(&host).await,
        offered_after_the_restart,
        "offers after the restart"
    );
    assert_eq!(offered_to(&db, plugin_id).await.len(), dates.len());
}

/// The fixture with `scan-media` counting its offers, read back in three
/// digits through the `count` task. Each offer copies the item, temp-dir path
/// included, into the fixture's one-page memory, whose bump allocator never
/// frees, so every offer starts again at the allocator's first address.
/// Otherwise a few hundred offers fill the page (fewer under a long TMPDIR),
/// and the trap restarts the guest and its count.
fn counting_analyzer_wat() -> String {
    assert!(
        FIXTURE_WAT.contains("(global $bump (mut i32) (i32.const 4096))"),
        "the fixture's allocator start moved"
    );
    let scan_media = "(func (export \"scan-media\") (param i32) (result i32)";
    count_in_three_digits(&FIXTURE_WAT.replace(
        scan_media,
        &format!(
            "{scan_media} (global.set $bump (i32.const 4096)) \
             (global.set $events (i32.add (global.get $events) (i32.const 1)))"
        ),
    ))
}

/// How many items the counting analyzer loaded first in `host` was offered.
async fn offers(host: &WasmPluginHost) -> u32 {
    host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err()
        .parse()
        .unwrap()
}

/// The library manager over `db`, as the composition root builds it.
fn db_library(db: &ferrofin_db::Database) -> Arc<dyn ferrofin_traits::library::LibraryManager> {
    let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
        Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
    Arc::new(ferrofin_core::FerrofinLibraryManager::new(
        Arc::new(ferrofin_core::FerrofinItemRepository::new(
            db.clone(),
            lookup,
        )),
        Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
        Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
            db.clone(),
        )),
        Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
    ))
}

/// A movie row at `path`, created at `date` (unix microseconds; `None` is
/// undated).
fn dated_movie(
    id: uuid::Uuid,
    path: &std::path::Path,
    date: Option<i64>,
) -> ferrofin_db::entities::base_items::BaseItemEntity {
    ferrofin_db::entities::base_items::BaseItemEntity {
        id: ferrofin_db::store::guid_to_db(id),
        type_: ferrofin_core::item_type_lookup::stored_type_name(
            ferrofin_model::data::BaseItemKind::Movie,
        )
        .unwrap()
        .to_owned(),
        path: Some(path.to_string_lossy().into_owned()),
        date_created: date.and_then(chrono::DateTime::from_timestamp_micros),
        ..Default::default()
    }
}

/// The pass remembers which items it offered, not the newest DateCreated
/// (gl-733). An item that reaches the library after a pass with an older
/// DateCreated than the items that pass offered (moved or copied in with its
/// old file times, unpacked from an archive, a photo's EXIF date) is still
/// offered, and only once.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_added_after_a_pass_with_an_older_date_created_is_still_offered() {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "analyzer", &counting_analyzer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    let persistence = ferrofin_core::FerrofinItemPersistenceService::new(db.clone());
    persistence
        .save_items(&[dated_movie(
            uuid::Uuid::new_v4(),
            &dir.path().join("new.mkv"),
            Some(2_000_000),
        )])
        .await
        .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    host.set_runtime_collaborators(analysis_collaborators(db_library(&db)));
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    let task = host.analysis_task(&plugins, offered_store(&db)).unwrap();
    let progress = ferrofin_core::TaskProgress::default();
    task.execute(&progress).await.unwrap();
    assert_eq!(offers(&host).await, 1);

    // Brought in after the pass, with file times older than the movie's.
    persistence
        .save_items(&[dated_movie(
            uuid::Uuid::new_v4(),
            &dir.path().join("old.mkv"),
            Some(1_000_000),
        )])
        .await
        .unwrap();
    task.execute(&progress).await.unwrap();
    assert_eq!(offers(&host).await, 2, "the older item is offered");
    task.execute(&progress).await.unwrap();
    assert_eq!(offers(&host).await, 2, "and only once");
}

/// The upgrade from the watermark pass (gl-733): the items it had offered,
/// those created at or before its watermark and the undated ones, count as
/// offered and are not offered again; the ones it had put aside and the ones
/// after it are. The watermark is left as it was, for a previous version still
/// running beside this one, and when that version moves it on (offering what
/// it reached), the next pass counts those as offered too.
#[tokio::test(flavor = "multi_thread")]
async fn the_switch_from_the_watermark_offers_nothing_twice() {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "analyzer", &counting_analyzer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    let persistence = ferrofin_core::FerrofinItemPersistenceService::new(db.clone());
    let movie = |name: &str, date| dated_movie(uuid::Uuid::new_v4(), &dir.path().join(name), date);
    let put_aside = uuid::Uuid::new_v4();
    persistence
        .save_items(&[
            movie("before.mkv", Some(10)),
            movie("at.mkv", Some(20)),
            movie("undated.mkv", None),
            dated_movie(put_aside, &dir.path().join("put-aside.mkv"), Some(15)),
            movie("after.mkv", Some(21)),
        ])
        .await
        .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugin_id = host.plugins()[0].descriptor.id;
    // What the watermark pass left in the plugin's state.
    let state = dir.path().join(format!("{plugin_id}.state.json"));
    let set = |key: &str, value: Vec<u8>| {
        ferrofin_wasm::capabilities::set_state(Some(&state), key, Some(value)).unwrap();
    };
    set("host:scan-watermark", b"20".to_vec());
    set(
        "host:segment-policy-pending",
        serde_json::to_vec(&[put_aside]).unwrap(),
    );
    host.set_runtime_collaborators(analysis_collaborators(db_library(&db)));
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    let task = host.analysis_task(&plugins, offered_store(&db)).unwrap();
    let progress = ferrofin_core::TaskProgress::default();
    task.execute(&progress).await.unwrap();
    assert_eq!(
        offers(&host).await,
        2,
        "the put-aside item and the newer one"
    );
    assert_eq!(offered_to(&db, plugin_id).await.len(), 5);
    task.execute(&progress).await.unwrap();
    assert_eq!(offers(&host).await, 2, "nothing twice");
    let get = |key: &str| ferrofin_wasm::capabilities::get_state(Some(&state), key);
    assert_eq!(get("host:scan-watermark").as_deref(), Some(&b"20"[..]));
    assert_eq!(
        get("host:scan-watermark-switched").as_deref(),
        Some(&b"20"[..])
    );

    // A previous version still running beside this one offers a new item
    // and moves its watermark on; a newer item arrives after that, and one
    // copied in with old file times, which neither version offered.
    persistence
        .save_items(&[
            movie("beside.mkv", Some(30)),
            movie("newest.mkv", Some(40)),
            movie("old-copy.mkv", Some(5)),
        ])
        .await
        .unwrap();
    set("host:scan-watermark", b"30".to_vec());
    task.execute(&progress).await.unwrap();
    assert_eq!(
        offers(&host).await,
        4,
        "the newest and the old copy: the second switch takes only what is after the first"
    );
    assert_eq!(offered_to(&db, plugin_id).await.len(), 8);
    assert_eq!(
        get("host:scan-watermark-switched").as_deref(),
        Some(&b"30"[..])
    );
}

/// When the switch-over cannot be noted in the plugin's state (here, full),
/// the pass offers the plugin nothing: a repeat of the switch would count as
/// offered an item the pass had left for later. Once the state has room, the
/// switch is noted and the items after the watermark are offered.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_cannot_be_noted_offers_nothing_yet() {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "analyzer", &counting_analyzer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    let movie = |name: &str, date| dated_movie(uuid::Uuid::new_v4(), &dir.path().join(name), date);
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[movie("before.mkv", Some(10)), movie("after.mkv", Some(30))])
        .await
        .unwrap();
    let settings = WasmSettings::default().with_state_limit_mb(Some(1));
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || WasmPluginHost::load(&load_dir, &settings))
        .await
        .unwrap()
        .unwrap();
    let plugin_id = host.plugins()[0].descriptor.id;
    let state = dir.path().join(format!("{plugin_id}.state.json"));
    let set = |key: &str, value: Option<Vec<u8>>| {
        ferrofin_wasm::capabilities::set_state(Some(&state), key, value).unwrap();
    };
    set("host:scan-watermark", Some(b"20".to_vec()));
    // The guest's own data leaves 10 bytes of the 1 MiB cap: too few for the note.
    let filler = 1024 * 1024 - "filler".len() - "host:scan-watermark".len() - 2 - 10;
    set("filler", Some(vec![0; filler]));
    host.set_runtime_collaborators(analysis_collaborators(db_library(&db)));
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    let task = host.analysis_task(&plugins, offered_store(&db)).unwrap();
    let progress = ferrofin_core::TaskProgress::default();
    task.execute(&progress).await.unwrap();
    assert_eq!(offers(&host).await, 0, "nothing offered");
    assert_eq!(offered_to(&db, plugin_id).await.len(), 1, "the switch ran");

    set("filler", None);
    task.execute(&progress).await.unwrap();
    assert_eq!(offers(&host).await, 1, "the item after the watermark");
    assert_eq!(
        ferrofin_wasm::capabilities::get_state(Some(&state), "host:scan-watermark-switched")
            .as_deref(),
        Some(&b"20"[..])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn persisted_task_producer_registration_is_restored_only_for_a_loaded_guest() {
    use ferrofin_traits::media_segments::MediaSegmentProvider;
    let dir = tempfile::tempdir().unwrap();
    let wat = FIXTURE_WAT.replace(
        "(i32.store (i32.const 1156) (i32.const 1))",
        "(i32.store (i32.const 1156) (i32.const 0))",
    );
    write_fixture(dir.path(), "task-only", &wat);
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    assert!(host.media_segment_providers(&plugins).is_empty());
    let descriptor = host.plugins()[0].descriptor.clone();
    let output_dir = dir.path().join(format!("{}.segments", descriptor.id));
    std::fs::create_dir(&output_dir).unwrap();
    std::fs::write(output_dir.join(".ferrofin-config-incomplete"), b"partial").unwrap();
    assert!(
        host.media_segment_providers(&plugins).is_empty(),
        "failed or empty publication directories cannot register a task producer"
    );
    // A successful producer write persists this cache. No arbitrary DB provider rows are inspected.
    let producer = ferrofin_core::CachedMediaSegmentProvider::new(
        descriptor.name.clone(),
        descriptor.id,
        plugins.clone(),
        vec![ferrofin_model::data::BaseItemKind::Movie],
        dir.path().join(format!("{}.segments", descriptor.id)),
    );
    producer
        .cache_segments(uuid::Uuid::new_v4(), &[])
        .await
        .unwrap();
    drop(host);
    let load_dir = dir.path().to_path_buf();
    let restarted = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let providers = restarted.media_segment_providers(&plugins);
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name(), descriptor.name);
    for entry in std::fs::read_dir(&output_dir).unwrap().flatten() {
        if entry
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| uuid::Uuid::parse_str(stem).is_ok())
        {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    assert_eq!(
        restarted.media_segment_providers(&plugins).len(),
        1,
        "successful producer identity survives final-item cleanup"
    );
    std::fs::create_dir(
        dir.path()
            .join(format!("{}.segments", uuid::Uuid::new_v4())),
    )
    .unwrap();
    assert_eq!(
        restarted.media_segment_providers(&plugins).len(),
        1,
        "an unloaded descriptor cannot become a provider"
    );
}

/// Saves a real off/on transition during the guest's first output gate.
struct SwitchDuringWriteFolders {
    inner: Arc<ferrofin_core::FerrofinVirtualFolderManager>,
    reads: std::sync::atomic::AtomicUsize,
    provider_name: String,
}
#[async_trait::async_trait]
impl ferrofin_traits::library::VirtualFolderManager for SwitchDuringWriteFolders {
    async fn get_virtual_folders(
        &self,
    ) -> Result<Vec<ferrofin_model::entities_media::VirtualFolderInfo>, ServiceError> {
        let mut folders = self.inner.get_virtual_folders().await?;
        if self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            let mut options = folders[0].library_options.clone().unwrap();
            options.disabled_media_segment_providers = vec![self.provider_name.clone()];
            self.inner
                .update_library_options("Movies", &options)
                .await?;
            folders = self.inner.get_virtual_folders().await?;
            // The setting is already enabled again when the guest/driver receives its result.
            options.disabled_media_segment_providers.clear();
            self.inner
                .update_library_options("Movies", &options)
                .await?;
        }
        Ok(folders)
    }
    async fn add_virtual_folder(
        &self,
        name: &str,
        collection_type: Option<ferrofin_model::entities::CollectionTypeOptions>,
        options: &ferrofin_model::configuration::LibraryOptions,
    ) -> Result<Option<uuid::Uuid>, ServiceError> {
        self.inner
            .add_virtual_folder(name, collection_type, options)
            .await
    }
    async fn remove_virtual_folder(&self, name: &str) -> Result<(), ServiceError> {
        self.inner.remove_virtual_folder(name).await
    }
    async fn rename_virtual_folder(&self, name: &str, new_name: &str) -> Result<(), ServiceError> {
        self.inner.rename_virtual_folder(name, new_name).await
    }
    async fn add_media_path(
        &self,
        name: &str,
        path: &ferrofin_model::configuration::MediaPathInfo,
    ) -> Result<(), ServiceError> {
        self.inner.add_media_path(name, path).await
    }
    async fn update_media_path(
        &self,
        name: &str,
        path: &ferrofin_model::configuration::MediaPathInfo,
    ) -> Result<(), ServiceError> {
        self.inner.update_media_path(name, path).await
    }
    async fn remove_media_path(&self, name: &str, path: &str) -> Result<(), ServiceError> {
        self.inner.remove_media_path(name, path).await
    }
    async fn update_library_options(
        &self,
        name: &str,
        options: &ferrofin_model::configuration::LibraryOptions,
    ) -> Result<(), ServiceError> {
        self.inner.update_library_options(name, options).await
    }
}

/// The existing guest plus an actual canonical host import called from scan-media.
fn policy_writer_wat() -> String {
    let prelude = r#"
  (type $host-interface (instance
    (type $segment0 (record (field "segment-type" string) (field "start-ticks" s64) (field "end-ticks" s64)))
    (export "media-segment" (type $segment (eq $segment0)))
    (type $write (func (param "item-id" string) (param "segments" (list $segment)) (result (result (error string)))))
    (export "write-media-segments" (func (type $write)))
  ))
  (import "ferrofin:plugin/host@0.6.0" (instance $host (type $host-interface)))
  (alias export $host "write-media-segments" (func $write))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 32768))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $ret i32)
      (local.set $ret (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (local.get 3)))
      (local.get $ret)))
  (core instance $mem (instantiate $mem))
  (core func $write (canon lower (func $write) (memory (core memory $mem "memory")) (realloc (core func $mem "realloc")) string-encoding=utf8))
  (core instance $host-lowered (export "write" (func $write)))
"#;
    FIXTURE_WAT
        .replace("(memory (export \"memory\") 1)", "(import \"mem\" \"memory\" (memory 1)) (export \"memory\" (memory 0))")
        .replace("(core module $m", "(core module $m (import \"host\" \"write\" (func $write (param i32 i32 i32 i32 i32)))")
        .replace("(core instance $i (instantiate $m))", "(core instance $i (instantiate $m (with \"mem\" (instance $mem)) (with \"host\" (instance $host-lowered))))")
        .replace("(func (export \"scan-media\") (param i32) (result i32)",
            "(func (export \"scan-media\") (param i32) (result i32) (global.set $events (i32.add (global.get $events) (i32.const 1))) (call $write (i32.load (local.get 0)) (i32.load (i32.add (local.get 0) (i32.const 4))) (i32.const 0) (i32.const 0) (i32.const 2048))")
        .replace("(component", &format!("(component{prelude}"))
}

/// gl-1653: an uninstall made while the plugin's analysis runs leaves nothing
/// a new install would start from. The guest's segment write has passed the
/// host's check when the uninstall runs, and the pass records the page it
/// offered after the uninstall forgot the plugin's offers. A write made later
/// by another holder of the plugin's segment cache leaves nothing either.
#[tokio::test(flavor = "multi_thread")]
async fn an_uninstall_during_an_analysis_leaves_nothing_behind() {
    use ferrofin_traits::media_segments::MediaSegmentProvider;
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "policy-writer", &policy_writer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    let item = uuid::Uuid::new_v4();
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[dated_movie(item, &dir.path().join("a.mkv"), Some(1))])
        .await
        .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let id = host.plugins()[0].descriptor.id;
    let plugins: Arc<dyn PluginManager> = Arc::new(
        common::installed_plugins(dir.path(), host.registered_plugins())
            .with_offered_items(offered_store(&db)),
    );
    let mut collaborators = analysis_collaborators(db_library(&db));
    collaborators.plugins = Arc::clone(&plugins);
    collaborators.media_segments = Arc::new(common::RecordingSegments {
        uninstalls: Some((Arc::clone(&plugins), id)),
        ..Default::default()
    });
    host.set_runtime_collaborators(collaborators);
    let task = host.analysis_task(&plugins, offered_store(&db)).unwrap();
    task.execute(&ferrofin_core::TaskProgress::default())
        .await
        .unwrap();

    assert!(plugins.get_plugin(id).await.unwrap().is_none());
    let segments = dir.path().join(format!("{id}.segments"));
    assert!(!segments.exists(), "the segment cache is back");
    assert_eq!(
        offered_to(&db, id).await,
        Vec::<uuid::Uuid>::new(),
        "installed again, the plugin is offered the whole library"
    );
    ferrofin_core::CachedMediaSegmentProvider::new(
        "Hello".to_owned(),
        id,
        plugins,
        Vec::new(),
        segments.clone(),
    )
    .cache_segments(item, &[])
    .await
    .expect("the cache is gone, which fails nobody");
    assert!(!segments.exists(), "a later write put the cache back");
}

/// gl-2005: a stop ends the analysis at the item it is on. What the pass had
/// offered is recorded, that item and the later ones are not, and a run
/// started at once offers exactly those.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_analysis_keeps_its_offers_and_the_next_run_goes_on() {
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "policy-writer", &policy_writer_wat());
    let db = ferrofin_db::test_support::test_db().await;
    let items: Vec<uuid::Uuid> = (0..4).map(|_| uuid::Uuid::new_v4()).collect();
    let rows: Vec<_> = (1..)
        .zip(&items)
        .map(|(day, &id)| dated_movie(id, &dir.path().join(format!("{day}.mkv")), Some(day)))
        .collect();
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&rows)
        .await
        .unwrap();
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let id = host.plugins()[0].descriptor.id;
    let stopped = ferrofin_core::TaskProgress::default();
    let segments = Arc::new(common::RecordingSegments {
        stops: Some((stopped.clone(), 2)),
        ..Default::default()
    });
    let mut collaborators = analysis_collaborators(db_library(&db));
    collaborators.media_segments = Arc::clone(&segments) as _;
    host.set_runtime_collaborators(collaborators);
    let task = host.analysis_task(&manager(), offered_store(&db)).unwrap();
    let analysed = || -> Vec<uuid::Uuid> {
        // Each write first deletes the plugin's rows of the item.
        let written = segments.deleted.lock().unwrap();
        written.iter().map(|(item, _)| *item).collect()
    };

    task.execute(&stopped).await.unwrap();
    assert!(stopped.was_stopped(), "recorded as cancelled");
    assert_eq!(offered_to(&db, id).await, items[..1]);

    let next = ferrofin_core::TaskProgress::default();
    task.execute(&next).await.unwrap();
    assert!(!next.was_stopped());
    let mut all = items.clone();
    all.sort_unstable();
    assert_eq!(offered_to(&db, id).await, all);
    // The call the stop left was finished, and its item offered once more.
    let expected = [items[0], items[1], items[1], items[2], items[3]];
    assert_eq!(analysed(), expected);
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn analyzer_retains_a_host_skipped_write_even_when_library_is_reenabled_before_reply() {
    use ferrofin_traits::library::VirtualFolderManager;
    use ferrofin_traits::media_segments::MediaSegmentManager;
    init_test_logging();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), "policy-writer", &policy_writer_wat());
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    let item = uuid::Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01").unwrap();
    let db = ferrofin_db::test_support::test_db().await;
    let media = dir.path().join("media");
    let library = common::persisted_movie_library(&db, &media, item).await;
    assert_eq!(
        host.plugins().len(),
        1,
        "the policy writer must instantiate"
    );
    let inner = Arc::new(ferrofin_core::FerrofinVirtualFolderManager::new(
        dir.path().join("views"),
    ));
    inner
        .add_virtual_folder(
            "Movies",
            None,
            &ferrofin_model::configuration::LibraryOptions {
                path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
                    path: media.to_string_lossy().into_owned(),
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let folders = Arc::new(SwitchDuringWriteFolders {
        inner: inner.clone(),
        reads: std::sync::atomic::AtomicUsize::new(0),
        provider_name: host.plugins()[0].descriptor.name.clone(),
    });
    let offered = offered_store(&db);
    let records = db.clone();
    let manager = Arc::new(
        ferrofin_core::FerrofinMediaSegmentManager::new(db, library.clone())
            .with_virtual_folders(folders),
    );
    let historical = ferrofin_model::media_segments::MediaSegmentDto {
        item_id: item,
        type_: ferrofin_model::media_segments::MediaSegmentType::Intro,
        start_ticks: 1,
        end_ticks: 100,
        ..Default::default()
    };
    ferrofin_traits::media_segments::MediaSegmentProvider::cache_segments(
        &ferrofin_core::CachedMediaSegmentProvider::new(
            host.plugins()[0].descriptor.name.clone(),
            host.plugins()[0].descriptor.id,
            plugins.clone(),
            vec![ferrofin_model::data::BaseItemKind::Movie],
            dir.path()
                .join(format!("{}.segments", host.plugins()[0].descriptor.id)),
        ),
        item,
        &[historical],
    )
    .await
    .unwrap();
    for provider in host.media_segment_providers(&plugins) {
        manager.register_segment_provider(provider);
    }
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        handle: tokio::runtime::Handle::current(),
        library,
        media_segments: manager.clone(),
        plugins: plugins.clone(),
        lyrics: Arc::new(common::StubLyrics::default()),
        subtitles: Arc::new(common::StubSubtitles::default()),
        collections: Arc::new(common::StubCollections::default()),
        media_streams: Arc::new(common::StubStreams),
        extractor: Arc::new(common::StubExtractor::default()),
        analysis: Arc::new(tokio::sync::Semaphore::new(1)),
        users: Arc::new(common::StubUsers),
        user_data: Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: Arc::new(common::StubTv),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let task = host.analysis_task(&plugins, offered).unwrap();
    let progress = ferrofin_core::TaskProgress::default();
    let plugin_id = host.plugins()[0].descriptor.id;
    let snapshot = dir.path().join(format!(
        "{}.segments/{item}.json",
        host.plugins()[0].descriptor.id
    ));
    task.execute(&progress).await.unwrap();
    let virtual_folders = inner.get_virtual_folders().await.unwrap();
    let disabled_media_segment_providers = &virtual_folders[0]
        .library_options
        .as_ref()
        .unwrap()
        .disabled_media_segment_providers;
    assert!(
        disabled_media_segment_providers.is_empty(),
        "{disabled_media_segment_providers:?}"
    );
    let retained: Vec<ferrofin_model::media_segments::MediaSegmentDto> =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    assert_eq!(
        retained.len(),
        1,
        "the real host suppressed the first guest's empty replacement"
    );
    assert_eq!(
        offered_to(&records, plugin_id).await,
        Vec::<uuid::Uuid>::new(),
        "a refused write leaves the item to be offered again"
    );
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('1'), "{count}");
    task.execute(&progress).await.unwrap();
    let replaced: Vec<ferrofin_model::media_segments::MediaSegmentDto> =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    assert!(replaced.is_empty(), "{replaced:?}");
    assert_eq!(offered_to(&records, plugin_id).await, [item]);
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('2'), "{count}");
    task.execute(&progress).await.unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('2'), "{count}");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn state_only_analyzer_is_not_advertised_or_blocked_as_a_segment_producer() {
    use ferrofin_traits::media_segments::MediaSegmentManager;
    use ferrofin_traits::persistence::ItemPersistenceService;
    let dir = tempfile::tempdir().unwrap();
    let wat = FIXTURE_WAT.replace("(func (export \"scan-media\") (param i32) (result i32)",
        "(func (export \"scan-media\") (param i32) (result i32) (global.set $events (i32.add (global.get $events) (i32.const 1)))");
    write_fixture(dir.path(), "state-only", &wat);
    let load_dir = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(&load_dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let plugins: Arc<dyn PluginManager> = Arc::new(common::EnabledStub(b"{}".to_vec()));
    assert!(host.media_segment_providers(&plugins).is_empty());
    let library = Arc::new(common::OneMovieLibrary {
        seen: std::sync::Mutex::new(None),
    });
    let item = uuid::Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01").unwrap();
    let db = ferrofin_db::test_support::test_db().await;
    ferrofin_core::FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[ferrofin_traits::library::LibraryManager::get_item_by_id(
            library.as_ref(),
            item,
        )
        .await
        .unwrap()
        .unwrap()])
        .await
        .unwrap();
    let folders = Arc::new(ferrofin_core::FerrofinVirtualFolderManager::new(
        dir.path().join("views"),
    ));
    folders
        .add_virtual_folder(
            "Movies",
            None,
            &ferrofin_model::configuration::LibraryOptions {
                path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
                    path: "/".to_owned(),
                }],
                disabled_media_segment_providers: vec![host.plugins()[0].descriptor.name.clone()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let records = db.clone();
    let manager = Arc::new(
        ferrofin_core::FerrofinMediaSegmentManager::new(db, library.clone())
            .with_virtual_folders(folders),
    );
    for candidate in host.media_segment_provider_candidates(&plugins) {
        assert!(
            !manager
                .adopt_loaded_segment_provider(candidate)
                .await
                .unwrap()
        );
    }
    let registered_segment_providers = manager.registered_segment_providers();
    assert!(
        registered_segment_providers.is_empty(),
        "{registered_segment_providers:?}"
    );
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        handle: tokio::runtime::Handle::current(),
        library: db_library(&records),
        media_segments: manager.clone(),
        plugins: plugins.clone(),
        lyrics: Arc::new(common::StubLyrics::default()),
        subtitles: Arc::new(common::StubSubtitles::default()),
        collections: Arc::new(common::StubCollections::default()),
        media_streams: Arc::new(common::StubStreams),
        extractor: Arc::new(common::StubExtractor::default()),
        analysis: Arc::new(tokio::sync::Semaphore::new(1)),
        users: Arc::new(common::StubUsers),
        user_data: Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: Arc::new(common::StubTv),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let task = host
        .analysis_task(&plugins, offered_store(&records))
        .unwrap();
    task.execute(&ferrofin_core::TaskProgress::default())
        .await
        .unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('1'), "{count}");
    task.execute(&ferrofin_core::TaskProgress::default())
        .await
        .unwrap();
    let count = host.plugins()[0]
        .run_task_for_test("count".to_owned())
        .await
        .unwrap_err();
    assert!(count.contains('1'), "{count}");
    let registered_segment_providers = manager.registered_segment_providers();
    assert!(
        registered_segment_providers.is_empty(),
        "{registered_segment_providers:?}"
    );
}
