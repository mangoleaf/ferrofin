//! What a plugin is told of a saved watch state, and what becomes of the events
//! a busy one has no room for. (`declared_access.rs`: which plugin gets which
//! event.)

use std::sync::{Arc, Mutex};

use ferrofin_model::entities::UserDataSaveReason;
use ferrofin_traits::events::EventManager as _;
use ferrofin_traits::library::UserDataManager;
use ferrofin_traits::plugins::PluginManager;
use ferrofin_wasm::{TEST_FIXTURE_WAT, WasmPluginHost, WasmSettings};
use uuid::Uuid;

mod common;
use common::{
    AnnouncingUserData, EnabledStub, analyzing_nothing, built_for, declaring, keeping_event,
    kept_event,
};

const USER: Uuid = Uuid::from_u128(0xCA11);
/// The stub library's one movie.
const ITEM: Uuid = Uuid::from_u128(0xaaaa_aaaa_bbbb_cccc_dddd_eeee_eeee_ff01);

/// `fixture` with a task that marks [`ITEM`] as [`USER`]'s favorite.
fn writing_favorite(fixture: &str) -> String {
    let prelude = r#"
  (type $host-interface (instance
    (type $like0 (enum "like" "dislike" "clear"))
    (export "like-change" (type $like (eq $like0)))
    (type $update0 (record (field "played" (option bool)) (field "favorite" (option bool))
      (field "playback-position-ticks" (option s64)) (field "last-played-date" (option string))
      (field "play-count" (option u32)) (field "likes" (option $like))))
    (export "user-data-update" (type $update (eq $update0)))
    (type $write (func (param "user-id" string) (param "item-id" string) (param "update" $update)
      (result (result (error string)))))
    (export "set-user-data" (func (type $write)))
  ))
  (import "ferrofin:plugin/host@0.6.0" (instance $host (type $host-interface)))
  (alias export $host "set-user-data" (func $write))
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
    let imports = r#"(core module $m
    (import "host" "write" (func $write (param i32 i32)))
    (import "mem" "memory" (memory 1)) (export "memory" (memory 0))"#;
    let task = format!(
        r#"(data (i32.const 2300) "{USER}{ITEM}")
    ;; user-id, item-id and the update, favorite set, as one record.
    (data (i32.const 2400) "\fc\08\00\00\24\00\00\00\20\09\00\00\24\00\00\00\00\00\01\01")
    ;; run-task: "#
    );
    // Its answer lands at 2208, a tag first.
    let write = ";; 'f'av
      (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 102))
        (then
          (call $write (i32.const 2400) (i32.const 2208))
          (if (i32.load8_u (i32.const 2208)) (then unreachable))
          (i32.store (i32.const 768) (i32.const 0))
          (i32.store (i32.const 772) (i32.const 0))
          (return (i32.const 768))))
      ;; len-4 ids dispatch on the first byte";
    fixture
        .replace("(memory (export \"memory\") 1)", "")
        .replace("(core module $m", imports)
        .replace(";; run-task: ", &task)
        .replace(";; len-4 ids dispatch on the first byte", write)
        .replace(
            "(core instance $i (instantiate $m))",
            "(core instance $i (instantiate $m (with \"mem\" (instance $mem)) (with \"host\" (instance $host-lowered))))",
        )
        .replace("(component", &format!("(component{prelude}"))
}

async fn host_of(component: Vec<u8>, settings: WasmSettings) -> WasmPluginHost {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("plugin.wasm"), component).unwrap();
    let host = tokio::task::spawn_blocking(move || WasmPluginHost::load(dir.path(), &settings))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.plugins().len(), 1, "the plugin must load");
    host
}

fn enabled() -> Arc<dyn PluginManager> {
    Arc::new(EnabledStub(b"{}".to_vec()))
}

/// A save reaches the plugin as what is stored after it, with why it was
/// saved. What a player's progress reports save is left out.
#[tokio::test]
async fn a_saved_watch_state_reaches_the_plugin_with_its_reason() {
    let host = host_of(
        wat::parse_str(keeping_event(TEST_FIXTURE_WAT)).unwrap(),
        WasmSettings::default(),
    )
    .await;
    let user_data = Arc::new(AnnouncingUserData::default());
    let as_manager: Arc<dyn UserDataManager> = user_data.clone();
    let listener = host.watch_state_listener(&enabled(), &as_manager);

    assert!(!listener.hears_progress());
    for reason in [
        UserDataSaveReason::TogglePlayed,
        UserDataSaveReason::PlaybackFinished,
        UserDataSaveReason::Import,
    ] {
        listener.user_data_saved(USER, ITEM, reason).await.unwrap();
        // The queue is in order: the task runs after the event.
        let kept: serde_json::Value =
            serde_json::from_str(&kept_event(&host.plugins()[0]).await).unwrap();
        assert_eq!(
            kept,
            serde_json::json!({
                "UserId": USER,
                "ItemId": ITEM,
                "Reason": reason,
                "Played": true,
                "PlayCount": 2,
                "PlaybackPositionTicks": 70,
                "LastPlayedDate": "2026-12-31T20:15:00Z",
                "IsFavorite": false,
                "Likes": false,
            })
        );
    }
    assert_eq!(user_data.reads(), 3, "one read a save");
}

/// A plugin that writes a watch state is not told of it: a sync plugin would
/// answer its own write. Every other plugin is.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_is_not_told_of_its_own_write() {
    let dir = tempfile::tempdir().unwrap();
    let writer = wat::parse_str(writing_favorite(&keeping_event(TEST_FIXTURE_WAT))).unwrap();
    let other = keeping_event(TEST_FIXTURE_WAT).replace("eeeeeeeeffff", "eeeeeeee0000");
    std::fs::write(dir.path().join("a-writer.wasm"), writer).unwrap();
    std::fs::write(
        dir.path().join("b-other.wasm"),
        wat::parse_str(other).unwrap(),
    )
    .unwrap();
    let host = tokio::task::spawn_blocking(move || {
        WasmPluginHost::load(dir.path(), &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let user_data = Arc::new(AnnouncingUserData::default());
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        user_data: user_data.clone(),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let as_manager: Arc<dyn UserDataManager> = user_data.clone();
    let _ = user_data
        .listener
        .set(host.watch_state_listener(&enabled(), &as_manager));

    let [writer, other] = host.plugins() else {
        panic!("two plugins")
    };
    writer
        .run_task_for_test("fav".to_owned())
        .await
        .expect("written");
    assert_eq!(kept_event(writer).await, "", "its own write");
    let told: serde_json::Value = serde_json::from_str(&kept_event(other).await).unwrap();
    assert_eq!(told["IsFavorite"], true);
    assert_eq!(told["Reason"], "Import");
    assert_eq!(user_data.reads(), 1);
}

/// Nothing is read for a plugin that did not declare `users`, was built for
/// 0.5.0 or is disabled.
#[tokio::test]
async fn nothing_is_built_without_a_plugin_to_receive_it() {
    let undeclared = declaring(&analyzing_nothing(TEST_FIXTURE_WAT), &["web-scripts"]);
    let disabled: Arc<dyn PluginManager> = Arc::new(common::DisabledStub(b"{}".to_vec()));
    let user_data = Arc::new(AnnouncingUserData::default());
    let as_manager: Arc<dyn UserDataManager> = user_data.clone();
    for (plugin, manager) in [
        (wat::parse_str(undeclared).unwrap(), enabled()),
        (built_for("0.5.0", TEST_FIXTURE_WAT), enabled()),
        (wat::parse_str(TEST_FIXTURE_WAT).unwrap(), disabled),
    ] {
        let host = host_of(plugin, WasmSettings::default()).await;
        let listener = host.watch_state_listener(&manager, &as_manager);
        listener
            .user_data_saved(USER, ITEM, UserDataSaveReason::TogglePlayed)
            .await
            .unwrap();
    }
    assert_eq!(user_data.reads(), 0);
}

/// What a busy plugin's full queue loses is said once, not once an event.
#[tokio::test]
async fn events_a_full_queue_drops_are_reported_together() {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let settings = WasmSettings {
        event_queue_capacity: 1,
        ..WasmSettings::default()
    };
    let host = host_of(wat::parse_str(TEST_FIXTURE_WAT).unwrap(), settings).await;
    let bus = ferrofin_core::FerrofinEventManager::new();
    host.subscribe_events(&bus, &enabled());
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for _ in 0..500 {
        bus.publish("TaskCompleted", "{}").await.unwrap();
        tokio::task::yield_now().await;
    }
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_eq!(log.matches("events dropped").count(), 1, "{log}");
}
