//! Direct tests of the `host::Host` implementation on [`HostState`] — the
//! exact functions a guest reaches through the WIT boundary — without any
//! wasm involved. This keeps the host-side coverage independent of the
//! env-gated real-guest test (which exercises the same impl *through* a
//! component).

use std::sync::Arc;

use ferrofin_wasm::bindings::host::Host as _;
use ferrofin_wasm::bindings::{HostState, types};
use ferrofin_wasm::capabilities::Collaborators;

mod common;
use common::{EnabledStub, OneMovieLibrary, RecordingSegments, one_shot_http};

fn state(collaborators: Arc<std::sync::OnceLock<Collaborators>>) -> HostState {
    HostState {
        plugin_name: "host-impl-test".to_owned(),
        plugin_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff99".to_owned(),
        config_json: r#"{"k":"v"}"#.to_owned(),
        segment_policy_skipped: false,
        user_data_writes: 0,
        limits: wasmtime::StoreLimitsBuilder::new().build(),
        memory_limit_bytes: 1024 * 1024,
        http: Arc::new(
            ferrofin_wasm::capabilities::GuestHttp::new(std::time::Duration::from_secs(5)).unwrap(),
        ),
        http_timeout: std::time::Duration::from_secs(5),
        state_path: None,
        state_total_cap: 8 * 1024 * 1024,
        write_content_cap: 2 * 1024 * 1024,
        subtitle_extract_cap: 10 * 1024 * 1024,
        egress: std::sync::Arc::new(ferrofin_wasm::capabilities::EgressPolicy::parse(&[
            "*".to_owned()
        ])),
        collaborators,
        private_http_allowed: true, // tests hit a loopback listener
        // Time left for the capability calls these tests make.
        call_deadline: std::time::Instant::now() + std::time::Duration::from_secs(600),
        wasi: HostState::empty_wasi(),
        table: wasmtime::component::ResourceTable::new(),
    }
}

#[test]
fn log_and_get_config_work_at_every_level() {
    let mut s = state(Arc::new(std::sync::OnceLock::new()));
    for level in [
        types::LogLevel::Trace,
        types::LogLevel::Debug,
        types::LogLevel::Info,
        types::LogLevel::Warn,
        types::LogLevel::Error,
    ] {
        s.log(level, "hello from the test guest".to_owned());
    }
    assert_eq!(s.get_config(), r#"{"k":"v"}"#);
}

/// A `MakeWriter` collecting every formatted event into one shared buffer.
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What the text formatter (the file sink's) writes for `message` logged by
/// the guest at `info`.
fn logged_text(message: String) -> String {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        state(Arc::new(std::sync::OnceLock::new())).log(types::LogLevel::Info, message);
    });
    String::from_utf8(captured.0.lock().unwrap().clone()).unwrap()
}

/// gl-154: a guest's text is escaped data in a field of its own, never the
/// event's message, so a line break, a carriage return or an escape sequence
/// in it cannot forge a line in the plain-text log behind `/System/Logs`.
#[test]
fn a_guest_log_message_cannot_forge_a_log_line() {
    let text = logged_text(
        "real\n2026-10-24T00:00:00.000000Z ERROR ferrofin: forged\r\u{1b}[2K".to_owned(),
    );
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("wasm plugin log"), "{text}");
    assert!(
        text.contains(
            r#"guest_message="real\n2026-10-24T00:00:00.000000Z ERROR ferrofin: forged\r\u{1b}[2K""#
        ),
        "{text}"
    );
}

/// gl-154: a guest's message is cut at 8 KiB (on a character boundary) and
/// says so, so one call cannot write megabytes into the log.
#[test]
fn a_guest_log_message_is_cut_at_8_kib() {
    let text = logged_text("é".repeat(10_000));
    assert!(text.len() < 8 * 1024 + 256, "{} bytes", text.len());
    assert!(text.contains("(20000 bytes, truncated)"), "{text}");
    assert!(text.contains(&"é".repeat(4096)), "kept 8 KiB of it");
}

#[test]
fn clock_waits_are_clamped_to_the_call_deadline_then_trap() {
    use ferrofin_wasm::bindings::DeadlineClocks;
    use wasmtime_wasi::p2::bindings::clocks::monotonic_clock::Host as _;

    let mut s = state(Arc::new(std::sync::OnceLock::new()));
    // Time left: even an unrepresentable wait subscribes (clamped).
    s.call_deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut clocks = DeadlineClocks::view(&mut s);
    clocks.subscribe_duration(u64::MAX).unwrap();
    clocks.subscribe_instant(u64::MAX).unwrap();

    // Budget spent: any further wait traps.
    s.call_deadline = std::time::Instant::now();
    let mut clocks = DeadlineClocks::view(&mut s);
    for err in [
        clocks.subscribe_duration(0).unwrap_err(),
        clocks.subscribe_instant(0).unwrap_err(),
    ] {
        assert!(err.to_string().contains("deadline exceeded"), "{err}");
    }
}

/// gl-600: a fetch gets the call timeout, cut to the time left in the call,
/// and none at all once the time is up.
#[test]
fn a_fetch_is_held_to_the_time_left_in_the_call() {
    use ferrofin_wasm::bindings::fetch_timeout;
    use std::time::{Duration, Instant};

    let call = Duration::from_secs(30);
    let plenty = Instant::now() + Duration::from_secs(600);
    assert_eq!(fetch_timeout(call, plenty).unwrap(), call);
    let left = fetch_timeout(call, Instant::now() + Duration::from_secs(5)).unwrap();
    assert!(
        left <= Duration::from_secs(5) && left > Duration::from_secs(4),
        "{left:?}"
    );
    assert_eq!(
        fetch_timeout(call, Instant::now()).unwrap_err(),
        ferrofin_wasm::capabilities::OUT_OF_TIME
    );
}

/// gl-600: an `http-fetch` made with no time left in the call is refused
/// with the out-of-time error, before any request is sent.
#[tokio::test(flavor = "multi_thread")]
async fn http_fetch_with_no_time_left_is_out_of_time() {
    let cell = Arc::new(std::sync::OnceLock::new());
    let _ = cell.set(armed(tokio::runtime::Handle::current()));
    // The blocking HTTP client is built and dropped off the runtime, as on
    // the plugin thread.
    let err = tokio::task::spawn_blocking(move || {
        let mut s = state(cell);
        s.call_deadline = std::time::Instant::now();
        s.http_fetch(types::HttpRequest {
            method: "GET".to_owned(),
            url: "http://127.0.0.1:9/never".to_owned(),
            headers: Vec::new(),
            body: None,
        })
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err, ferrofin_wasm::capabilities::OUT_OF_TIME);
}

#[test]
fn capability_calls_fail_cleanly_before_collaborators_are_armed() {
    let mut s = state(Arc::new(std::sync::OnceLock::new()));
    let err = s
        .query_items(types::ItemQuery {
            kinds: Vec::new(),
            parent_id: None,
            search_term: None,
            limit: None,
            user_id: None,
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            genres: Vec::new(),
            sort_by: None,
            sort_descending: false,
            ids: Vec::new(),
        })
        .unwrap_err();
    assert!(err.contains("not available during plugin load"), "{err}");
    let err = s
        .write_media_segments(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01".to_owned(),
            Vec::new(),
        )
        .unwrap_err();
    assert!(err.contains("not available during plugin load"), "{err}");
}

#[test]
fn http_fetch_is_denied_during_plugin_load() {
    // Unarmed collaborators == inside a descriptor/default-config/tasks call
    // at load. http-fetch (the one outbound capability) must be refused there,
    // so a disabled plugin's load-time exports cannot phone home.
    let (url, _server) = one_shot_http("200 OK", b"leak");
    let mut s = state(Arc::new(std::sync::OnceLock::new()));
    let err = s
        .http_fetch(types::HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        })
        .unwrap_err();
    assert!(err.contains("not available during plugin load"), "{err}");
}

/// Collaborators of stubs, on `handle`.
fn armed(handle: tokio::runtime::Handle) -> Collaborators {
    Collaborators {
        lyrics: std::sync::Arc::new(common::StubLyrics::default()),
        subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
        collections: std::sync::Arc::new(common::StubCollections::default()),

        media_streams: std::sync::Arc::new(common::StubStreams),
        extractor: std::sync::Arc::new(common::StubExtractor::default()),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

        users: std::sync::Arc::new(common::StubUsers),
        user_data: std::sync::Arc::new(common::StubUserData),
        tv: std::sync::Arc::new(common::StubTv),
        handle,
        library: Arc::new(OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: Arc::new(RecordingSegments::default()),
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http_fetch_round_trips_once_collaborators_are_armed() {
    let (url, server) = one_shot_http("204 No Content", b"");
    let cell = Arc::new(std::sync::OnceLock::new());
    cell.set(armed(tokio::runtime::Handle::current()))
        .ok()
        .expect("fresh cell");
    // http-fetch uses a blocking client, so drive it off-runtime like the
    // plugin thread does.
    let response = tokio::task::spawn_blocking(move || {
        state(cell).http_fetch(types::HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        })
    })
    .await
    .unwrap()
    .expect("fetch succeeds");
    assert_eq!(response.status, 204);
    assert!(server.join().unwrap().starts_with(b"GET /hook"));
}

#[tokio::test(flavor = "multi_thread")]
async fn armed_capabilities_flow_through_the_trait_with_provider_scoping() {
    let segments = Arc::new(RecordingSegments::default());
    let cell = Arc::new(std::sync::OnceLock::new());
    cell.set(Collaborators {
        lyrics: std::sync::Arc::new(common::StubLyrics::default()),
        subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
        collections: std::sync::Arc::new(common::StubCollections::default()),

        media_streams: std::sync::Arc::new(common::StubStreams),
        extractor: std::sync::Arc::new(common::StubExtractor::default()),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

        users: std::sync::Arc::new(common::StubUsers),
        user_data: std::sync::Arc::new(common::StubUserData),
        tv: std::sync::Arc::new(common::StubTv),
        handle: tokio::runtime::Handle::current(),
        library: Arc::new(OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: segments.clone(),
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
    })
    .ok()
    .expect("fresh cell");

    let segments_for_assert = segments.clone();
    // Trait calls block on the runtime handle, so run them off-runtime the
    // way the plugin thread does.
    tokio::task::spawn_blocking(move || {
        let mut s = state(cell);
        let rows = s
            .query_items(types::ItemQuery {
                kinds: vec!["Movie".to_owned()],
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
            })
            .expect("query succeeds");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Big Buck Bunny");

        s.write_media_segments(
            rows[0].id.clone(),
            vec![types::MediaSegment {
                segment_type: "Intro".to_owned(),
                start_ticks: 0,
                end_ticks: 10,
            }],
        )
        .expect("write succeeds");
    })
    .await
    .unwrap();

    let created = segments_for_assert.created.lock().unwrap();
    assert_eq!(created.len(), 1);
    // The provider id is derived from the plugin id — never guest-supplied.
    assert_eq!(created[0].1, "wasm:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff99");
}

#[tokio::test(flavor = "multi_thread")]
async fn state_and_next_up_flow_through_the_host_trait() {
    // HostState holds a blocking reqwest client — build and drive it all on
    // a blocking thread (the same rule as the plugin runtime threads).
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        use ferrofin_wasm::bindings::host::Host as _;
        // Unarmed collaborators: next-up refuses during load, state works
        // (it is local, no exfil channel — allowed at load by design).
        let dir = tempfile::tempdir().unwrap();
        let mut s = state(Arc::new(std::sync::OnceLock::new()));
        s.state_path = Some(dir.path().join("p.state.json"));
        let err = s.next_up("00000000-0000-0000-0000-000000000001".into(), 5);
        assert!(err.unwrap_err().contains("during plugin load"));
        s.set_state("k".into(), Some(b"v".to_vec())).unwrap();
        assert_eq!(s.get_state("k".into()), Some(b"v".to_vec()));
        s.set_state("k".into(), None).unwrap();
        assert_eq!(s.get_state("k".into()), None);

        // Armed: next-up reaches the stub queue and enriches via user data.
        let cell = Arc::new(std::sync::OnceLock::new());
        cell.set(Collaborators {
            lyrics: std::sync::Arc::new(common::StubLyrics::default()),
            subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
            collections: std::sync::Arc::new(common::StubCollections::default()),

            media_streams: std::sync::Arc::new(common::StubStreams),
            extractor: std::sync::Arc::new(common::StubExtractor::default()),
            analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

            users: std::sync::Arc::new(common::StubUsers),
            user_data: std::sync::Arc::new(common::StubUserData),
            tv: std::sync::Arc::new(common::StubTv),
            handle,
            library: Arc::new(OneMovieLibrary {
                seen: std::sync::Mutex::new(None),
            }),
            media_segments: Arc::new(RecordingSegments::default()),
            plugins: Arc::new(EnabledStub(b"{}".to_vec())),
        })
        .ok()
        .unwrap();
        let mut s = state(cell);
        let items = s
            .next_up("00000000-0000-0000-0000-000000000001".into(), 5)
            .expect("next-up through the trait");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "Big Buck Bunny");

        // gl-275: each user-data write is debug; the call's one info line
        // names the plugin and counts them.
        let captured = Captured::default();
        let writer = captured.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(move || writer.clone())
                .finish(),
        );
        for _ in 0..2 {
            s.set_user_data(
                "00000000-0000-0000-0000-000000000001".into(),
                "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01".into(),
                types::UserDataUpdate {
                    played: Some(true),
                    favorite: None,
                    playback_position_ticks: None,
                },
            )
            .expect("write");
        }
        s.log_user_data_writes();
        // The count started again: nothing more to say.
        s.log_user_data_writes();
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("wasm plugin wrote user data"), "{text}");
        assert!(text.contains("host-impl-test"), "{text}");
        assert!(text.contains("writes=2"), "{text}");
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn host_reserved_state_keys_are_invisible_to_guests() {
    tokio::task::spawn_blocking(move || {
        use ferrofin_wasm::bindings::host::Host as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.state.json");
        // The host writes its watermark…
        ferrofin_wasm::capabilities::set_state(
            Some(&path),
            "host:scan-watermark",
            Some(b"42".to_vec()),
        )
        .unwrap();
        let mut s = state(Arc::new(std::sync::OnceLock::new()));
        s.state_path = Some(path);
        // …the guest can neither read nor rewrite nor delete it.
        assert_eq!(s.get_state("host:scan-watermark".into()), None);
        let err = s
            .set_state("host:scan-watermark".into(), Some(b"0".to_vec()))
            .unwrap_err();
        assert!(err.contains("reserved"), "{err}");
        let err = s.set_state("host:anything".into(), None).unwrap_err();
        assert!(err.contains("reserved"), "{err}");
    })
    .await
    .unwrap();
}

/// gl-1653: a guest still running after its plugin was uninstalled cannot put
/// the state file or its lock file back, and creates no collection the ledger
/// could not record. Loading, before any manager is armed, still writes.
#[tokio::test(flavor = "multi_thread")]
async fn an_uninstalled_plugin_writes_no_state() {
    use ferrofin_traits::plugins::{PluginDescriptor, PluginManager as _, RegisteredPlugin};
    let dir = tempfile::tempdir().unwrap();
    let id: uuid::Uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff99".parse().unwrap();
    let artifact = dir.path().join("hello.wasm");
    std::fs::write(&artifact, b"artifact").unwrap();
    let descriptor = PluginDescriptor {
        id,
        name: "host-impl-test".to_owned(),
        enabled: true,
        ..PluginDescriptor::default()
    };
    let plugins = Arc::new(common::installed_plugins(
        dir.path(),
        vec![RegisteredPlugin::new(descriptor, None).with_artifact(artifact)],
    ));
    let collections = Arc::new(common::StubCollections::default());
    let state_file = dir.path().join(format!("{id}.state.json"));
    // One guest call that stores a value and creates a collection, on a
    // blocking thread as the plugin's own thread is.
    let guest = |armed_with_manager: bool| {
        let cell = Arc::new(std::sync::OnceLock::new());
        if armed_with_manager {
            let mut cx = armed(tokio::runtime::Handle::current());
            cx.plugins = plugins.clone();
            cx.collections = collections.clone();
            cell.set(cx).ok().expect("fresh cell");
        }
        let state_path = state_file.clone();
        tokio::task::spawn_blocking(move || {
            let mut s = state(cell);
            s.state_path = Some(state_path);
            (
                s.set_state("k".into(), Some(b"v".to_vec())),
                s.create_collection("Best".to_owned(), Vec::new()),
            )
        })
    };
    let (loading, _) = guest(false).await.unwrap();
    loading.expect("state works while the plugin loads");
    let (wrote, created) = guest(true).await.unwrap();
    wrote.expect("installed");
    created.expect("installed");
    assert!(state_file.exists());
    assert_eq!(collections.writes.lock().unwrap().len(), 1);

    plugins.remove_plugin(id).await.expect("uninstall");
    let (wrote, created) = guest(true).await.unwrap();
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["manager"], "nothing of the plugin is back");
    assert!(wrote.unwrap_err().contains("uninstalled"));
    assert!(created.unwrap_err().contains("uninstalled"));
    assert_eq!(
        collections.writes.lock().unwrap().len(),
        1,
        "no collection the ledger cannot record"
    );
}
