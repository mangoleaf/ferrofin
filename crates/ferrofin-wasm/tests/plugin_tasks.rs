//! A plugin's tasks: the schedule each comes with, and the steps a long one
//! runs in.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrofin_core::plugin_manager::{FerrofinPluginManager, RegisteredPlugin};
use ferrofin_core::{FerrofinTaskManager, TaskProgress};
use ferrofin_model::dto::DayOfWeek;
use ferrofin_model::tasks::{TaskTriggerInfo, TaskTriggerInfoType};
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::tasks::ScheduledTask;
use ferrofin_util::ticks::TICKS_PER_MINUTE;
use ferrofin_wasm::bindings::types;
use ferrofin_wasm::{LoadedPlugin, TEST_FIXTURE_WAT, WasmPluginHost, WasmSettings};

mod common;
use common::clock_sleeper_wat;

/// How long one step of [`stepping`] takes: four of them take longer than a
/// single call may.
const STEP: Duration = Duration::from_millis(700);

/// The fixture whose `greet` task does `step`. That finds the number of steps
/// done in `$n`, and answers `more`, with it as percentage times 25 and as
/// cursor, by going on.
fn stepping(step: &str) -> String {
    let start = "      ;; \"ok\" (len 2) -> ok\n";
    let count = format!(
        r#"(if (i32.eq (local.get $len) (i32.const 5)) (then
          (if (local.get $more) (then
            (local.set $n (i32.sub (i32.load8_u (local.get $cptr)) (i32.const 48)))))
          (local.set $n (i32.add (local.get $n) (i32.const 1)))
          (i32.store (i32.const 768) (i32.const 0))
          (i32.store (i32.const 772) (i32.const 1))
          (f32.store (i32.const 776)
            (f32.mul (f32.const 25) (f32.convert_i32_u (local.get $n))))
          (i32.store8 (i32.const 310) (i32.add (i32.const 48) (local.get $n)))
          (i32.store (i32.const 780) (i32.const 310))
          (i32.store (i32.const 784) (i32.const 1))
          {step}
          (return (i32.const 768))))
      ;; "ok" (len 2) -> ok
"#
    );
    let params = "(param $clen i32)\n      (result i32)";
    let fixture = clock_sleeper_wat();
    assert!(fixture.contains(start) && fixture.contains(params));
    fixture
        .replace(start, &count)
        .replace(params, &format!("{params}\n      (local $n i32)"))
}

/// Sleeps for a [`STEP`], and is done with the fourth.
fn four_slow_steps() -> String {
    stepping(&format!(
        "(call $block (call $subscribe-duration (i64.const {})))
         (if (i32.eq (local.get $n) (i32.const 4))
           (then (i32.store (i32.const 772) (i32.const 0))))",
        STEP.as_nanos()
    ))
}

/// A loaded plugin, its manager, and its first task as the scheduler has it.
struct Loaded {
    plugin: Arc<LoadedPlugin>,
    plugins: Arc<dyn PluginManager>,
    task: Arc<dyn ScheduledTask>,
    _host: WasmPluginHost,
    dir: tempfile::TempDir,
}

/// Loads `fixture`, each of whose calls may take two seconds.
async fn load(fixture: &str) -> Loaded {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fixture.wasm"),
        wat::parse_str(fixture).expect("fixture WAT must compile"),
    )
    .unwrap();
    let path = dir.path().to_path_buf();
    let settings = WasmSettings {
        call_timeout_secs: 2,
        ..WasmSettings::default()
    };
    let host = tokio::task::spawn_blocking(move || WasmPluginHost::load(&path, &settings))
        .await
        .unwrap()
        .unwrap();
    let plugin = Arc::clone(host.plugins().first().expect("the plugin must load"));
    let plugins: Arc<dyn PluginManager> = Arc::new(FerrofinPluginManager::new(
        vec![RegisteredPlugin::new(plugin.descriptor.clone(), None)],
        dir.path().join("plugins"),
    ));
    let task = host.scheduled_tasks(&plugins).swap_remove(0);
    Loaded {
        plugin,
        plugins,
        task,
        _host: host,
        dir,
    }
}

/// Runs the task of `loaded`, answering its outcome and how long it took.
fn started(
    loaded: &Loaded,
    progress: &TaskProgress,
) -> tokio::task::JoinHandle<(Result<(), String>, Duration)> {
    let (task, progress) = (Arc::clone(&loaded.task), progress.clone());
    tokio::spawn(async move {
        let since = Instant::now();
        let outcome = task.execute(&progress).await.map_err(|e| e.to_string());
        (outcome, since.elapsed())
    })
}

/// Waits until the run reports `percent`.
async fn reports(progress: &TaskProgress, percent: f64) {
    let reported = async {
        while progress.reported() != Some(percent) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), reported)
        .await
        .unwrap_or_else(|_| panic!("never at {percent} %"));
}

#[tokio::test]
async fn a_task_of_several_steps_outlasts_one_call_and_shows_its_progress() {
    let loaded = load(&four_slow_steps()).await;
    let progress = TaskProgress::default();
    let run = started(&loaded, &progress);
    assert_eq!(progress.reported(), None);
    for percent in [25.0, 50.0, 75.0] {
        reports(&progress, percent).await;
    }
    let (outcome, took) = run.await.unwrap();
    assert_eq!(outcome, Ok(()));
    assert!(took > Duration::from_secs(2), "four steps took {took:?}");
    assert!(!progress.was_stopped());
}

#[tokio::test]
async fn a_page_answers_between_the_steps_of_a_task() {
    let loaded = load(&four_slow_steps()).await;
    let progress = TaskProgress::default();
    let run = started(&loaded, &progress);
    reports(&progress, 25.0).await;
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
    let page = loaded
        .plugin
        .handle_request_for_test(request)
        .await
        .unwrap();
    assert_eq!(page.body, b"pong");
    let at = progress.reported();
    assert!(
        at <= Some(50.0),
        "behind more than the running step: {at:?}"
    );
    assert_eq!(run.await.unwrap().0, Ok(()));
}

#[tokio::test]
async fn a_stop_ends_a_task_within_its_step() {
    let loaded = load(&four_slow_steps()).await;
    let progress = TaskProgress::default();
    let run = started(&loaded, &progress);
    reports(&progress, 25.0).await;
    progress.cancel_token().cancel();
    assert_eq!(run.await.unwrap().0, Ok(()));
    assert!(progress.was_stopped());
    assert_eq!(progress.reported(), Some(25.0), "no step was awaited since");
}

#[tokio::test]
async fn disabling_the_plugin_ends_its_task_between_two_steps() {
    let loaded = load(&four_slow_steps()).await;
    let progress = TaskProgress::default();
    let run = started(&loaded, &progress);
    reports(&progress, 25.0).await;
    let id = loaded.plugin.descriptor.id;
    loaded.plugins.disable_plugin(id).await.unwrap();
    assert_eq!(run.await.unwrap().0, Ok(()));
    assert!(progress.was_stopped());
    assert_eq!(progress.reported(), Some(50.0), "the step it was in");

    // Disabled from the start, there is nothing to stop.
    let progress = TaskProgress::default();
    assert_eq!(started(&loaded, &progress).await.unwrap().0, Ok(()));
    assert!(!progress.was_stopped());
    assert_eq!(progress.reported(), None);
}

#[tokio::test]
async fn a_task_that_does_not_move_on_is_ended_with_an_error() {
    // Every step answers as the first: 25 %, cursor "1".
    let unmoving = stepping("").replace("(if (local.get $more) (then", "(if (i32.const 0) (then");
    let loaded = load(&unmoving).await;
    let progress = TaskProgress::default();
    let (outcome, _) = started(&loaded, &progress).await.unwrap();
    let error = outcome.unwrap_err();
    assert!(error.contains("did not move on in 100 steps"), "{error}");

    // The plugin itself is fine.
    let ok = loaded.plugin.run_task_for_test("ok".to_owned()).await;
    assert_eq!(ok, Ok(()));
}

/// Either of the two is enough to have moved on.
#[rstest::rstest]
#[case::by_its_cursor(
    "(f32.const 1)",
    "(i32.add (i32.const 48) (i32.rem_u (global.get $events) (i32.const 2)))"
)]
#[case::by_its_percentage("(f32.convert_i32_u (global.get $events))", "(i32.const 49)")]
#[tokio::test]
async fn a_task_that_moves_on_may_take_more_steps(#[case] percent: &str, #[case] cursor: &str) {
    let loaded = load(&stepping(&format!(
        "(global.set $events (i32.add (global.get $events) (i32.const 1)))
         (f32.store (i32.const 776) {percent})
         (i32.store8 (i32.const 310) {cursor})
         (if (i32.eq (global.get $events) (i32.const 120))
           (then (i32.store (i32.const 772) (i32.const 0))))"
    )))
    .await;
    let (outcome, _) = started(&loaded, &TaskProgress::default()).await.unwrap();
    assert_eq!(outcome, Ok(()));
}

#[tokio::test]
async fn a_later_step_that_fails_ends_the_task() {
    let second = |does: &str| {
        stepping(&format!(
            "(if (i32.eq (local.get $n) (i32.const 2)) (then {does}))"
        ))
    };
    let refusing = load(&second(
        "(i32.store (i32.const 768) (i32.const 1))
         (i32.store (i32.const 772) (i32.const 208))
         (i32.store (i32.const 776) (i32.const 6))",
    ))
    .await;
    let progress = TaskProgress::default();
    let error = started(&refusing, &progress).await.unwrap().0.unwrap_err();
    assert!(error.contains("kaboom"), "{error}");
    assert_eq!(progress.reported(), Some(25.0));

    // Three calls that trap in a row put a plugin out of use. Of a run, only
    // the step that trapped counts.
    let trapping = load(&second("unreachable")).await;
    let traps = async |again: usize| {
        let progress = TaskProgress::default();
        started(&trapping, &progress).await.unwrap().0.unwrap_err();
        for _ in 0..again {
            let trap = trapping.plugin.run_task_for_test("trap".to_owned());
            trap.await.unwrap_err();
        }
        trapping.plugin.run_task_for_test("ok".to_owned()).await
    };
    assert_eq!(traps(1).await, Ok(()));
    let error = traps(2).await.unwrap_err();
    assert!(error.contains("disabled until restart"), "{error}");
}

#[tokio::test]
async fn an_oversized_cursor_fails_the_task() {
    // One byte too many, from pages that hold only zeros.
    let oversized = stepping(
        "(i32.store (i32.const 780) (i32.const 65536))
         (i32.store (i32.const 784) (i32.const 65537))",
    )
    .replace(
        "(memory (export \"memory\") 1)",
        "(memory (export \"memory\") 3)",
    );
    let loaded = load(&oversized).await;
    let (outcome, _) = started(&loaded, &TaskProgress::default()).await.unwrap();
    let error = outcome.unwrap_err();
    assert!(error.contains("cursor exceeds 64 KiB"), "{error}");
}

/// The fixture whose `greet` task comes with `triggers`: the tag, the payload
/// and, for a weekly one, the minute.
fn scheduled(triggers: &[[u32; 3]]) -> String {
    let words = |words: &[u32]| {
        let bytes = words.iter().flat_map(|word| word.to_le_bytes());
        bytes.fold(String::new(), |all, byte| format!("{all}\\{byte:02x}"))
    };
    let count = u32::try_from(triggers.len()).unwrap();
    let data = format!(
        "(data (i32.const 672) \"{}\")\n    (data (i32.const 2304) \"{}\")\n    (func (export \"tasks\")",
        words(&[2304, count]),
        words(&triggers.concat()),
    );
    TEST_FIXTURE_WAT.replace("(func (export \"tasks\")", &data)
}

#[tokio::test]
async fn a_task_comes_with_its_schedule_until_an_administrator_saves_another() {
    let first = load(&scheduled(&[[0, 5, 0], [1, 240, 0], [2, 5, 90], [3, 0, 0]])).await;
    let trigger = |type_| TaskTriggerInfo {
        type_,
        ..TaskTriggerInfo::default()
    };
    let own = [
        TaskTriggerInfo {
            interval_ticks: Some(15 * TICKS_PER_MINUTE),
            ..trigger(TaskTriggerInfoType::IntervalTrigger)
        },
        TaskTriggerInfo {
            time_of_day_ticks: Some(240 * TICKS_PER_MINUTE),
            ..trigger(TaskTriggerInfoType::DailyTrigger)
        },
        TaskTriggerInfo {
            time_of_day_ticks: Some(90 * TICKS_PER_MINUTE),
            day_of_week: Some(DayOfWeek::Friday),
            ..trigger(TaskTriggerInfoType::WeeklyTrigger)
        },
        trigger(TaskTriggerInfoType::StartupTrigger),
    ];
    let store = first.dir.path().join("triggers.json");
    let started_with = |loaded: &Loaded| {
        let tasks = FerrofinTaskManager::new();
        tasks.set_trigger_store(store.clone());
        tasks.register(Arc::clone(&loaded.task));
        tasks
    };
    let key = first.task.key().to_owned();
    let shown = |tasks: &FerrofinTaskManager| tasks.get(&key).expect("the task").triggers;

    let tasks = started_with(&first);
    assert_eq!(shown(&tasks), own);
    tasks.set_triggers(&key, &own[1..2]).unwrap();
    assert_eq!(shown(&started_with(&first)), own[1..2]);
    // Removed: neither a restart nor an update with another schedule of its
    // own brings one back.
    tasks.set_triggers(&key, &[]).unwrap();
    assert_eq!(shown(&started_with(&first)), []);
    let updated = load(&scheduled(&[[3, 0, 0]])).await;
    assert_eq!(updated.task.default_triggers().len(), 1);
    assert_eq!(shown(&started_with(&updated)), []);
}
