//! End-to-end test against the REAL example guest (`examples/wasm-hello`),
//! built from source at test time — no committed `.wasm` (artifact policy).
//!
//! Gated behind `FERROFIN_WASM_GUEST_TESTS=1` because the guest build needs
//! the wasm32-wasip2 target and a few minutes of cold compile. CI always sets
//! it; locally it returns early with a message unless opted in, and the
//! harness counts that as a pass. It keeps the variable instead of
//! `#[ignore]`, unlike the other opt-in suites, because CI must run it in its
//! ordinary test pass, which runs no ignored tests.
//!
//! This test also produces the **measured RSS-per-plugin** number that
//! validates (or corrects) the `FERROFIN_WASM_MEMORY_LIMIT_MB=128` default —
//! read the printed `RSS delta` lines in the test output.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::entities::ImageType;
use ferrofin_traits::events::EventManager;
use ferrofin_traits::library::SimilarItemsQuery;
use ferrofin_traits::plugins::{PluginManager, PluginRequestHandler as _};
use ferrofin_wasm::capabilities::Collaborators;
use ferrofin_wasm::{WasmPluginHost, WasmSettings};

mod common;
#[path = "common/lists.rs"]
mod lists;
use common::{EnabledStub, OneMovieLibrary, RecordingSegments, one_shot_http};

/// Resident set size of this process in KiB, from `/proc/self/status`.
fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("VmRSS present")
}

/// The reference plugin, built and loaded with the default settings, or `None`
/// (with an explanation) when this run is not to build it.
async fn loaded_guest() -> Option<WasmPluginHost> {
    loaded_guest_in(tempfile::tempdir().unwrap().path()).await
}

/// [`loaded_guest`] from the plugin directory `dir`, where it keeps its state.
async fn loaded_guest_in(dir: &std::path::Path) -> Option<WasmPluginHost> {
    if std::env::var("FERROFIN_WASM_GUEST_TESTS").as_deref() != Ok("1") {
        eprintln!("SKIP: set FERROFIN_WASM_GUEST_TESTS=1 to build+run the real guest");
        return None;
    }
    let artifact = tokio::task::spawn_blocking(build_guest).await.unwrap()?;
    // The guest logs why the host refused it an item.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("ferrofin_wasm=debug")
        .with_test_writer()
        .try_init();
    std::fs::copy(&artifact, dir.join("hello.wasm")).unwrap();
    let dir = dir.to_owned();
    let host =
        tokio::task::spawn_blocking(move || WasmPluginHost::load(&dir, &WasmSettings::default()));
    Some(host.await.unwrap().unwrap())
}

/// The status and the text the plugin answers `path` with, for a signed-in
/// user or, without one, an administrator's API key.
async fn get(
    host: &WasmPluginHost,
    path: &str,
    query: &str,
    user_id: Option<uuid::Uuid>,
) -> (u16, String) {
    ask("GET", host, path, query, user_id).await
}

/// [`get`] by another method.
async fn ask(
    method: &str,
    host: &WasmPluginHost,
    path: &str,
    query: &str,
    user_id: Option<uuid::Uuid>,
) -> (u16, String) {
    let dispatcher =
        ferrofin_wasm::WasmRequestDispatcher::new(host, Arc::new(EnabledStub(b"{}".to_vec())));
    let request = ferrofin_traits::plugins::PluginWebRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers: vec![],
        body: None,
        user_id,
        is_admin: user_id.is_none(),
        is_authenticated: true,
    };
    let reply = dispatcher.handle(host.plugins()[0].descriptor.id, request);
    let reply = reply.await.unwrap().expect("known plugin");
    (reply.status, String::from_utf8(reply.body).unwrap())
}

/// A search by hand for a movie's subtitles in `language`.
fn subtitle_request(language: &str) -> ferrofin_traits::subtitles::SubtitleSearchRequest {
    ferrofin_traits::subtitles::SubtitleSearchRequest {
        item_id: uuid::Uuid::from_u128(0xB0B),
        language: language.to_owned(),
        two_letter_iso_language_name: None,
        is_perfect_match: None,
        is_automated: false,
        search_all_providers: None,
        content_type: ferrofin_traits::subtitles::SubtitleMediaType::Movie,
        name: None,
        series_name: None,
        production_year: None,
        parent_index_number: None,
        index_number: None,
        index_number_end: None,
        provider_ids: std::collections::HashMap::new(),
        runtime_ticks: None,
        media_path: None,
        imdb_id: None,
        disabled_subtitle_fetchers: Vec::new(),
        subtitle_fetcher_order: Vec::new(),
    }
}

/// Builds the example guest and returns the component artifact path, or
/// `None` (with an explanation) when the wasm toolchain is unavailable.
fn build_guest() -> Option<PathBuf> {
    let guest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/wasm-hello");
    let output = Command::new("cargo")
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            "wasm32-wasip2",
        ])
        .current_dir(&guest_dir)
        // Let the island's own rust-toolchain.toml govern — the test runner's
        // toolchain pin would otherwise leak in and miss the wasm target.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO")
        // TMPDIR is this test run's scratch directory. A compiler-cache daemon
        // this build starts (sccache) would keep it after the run, and a deep
        // one overflows sccache's startup socket path (SUN_LEN).
        .env_remove("TMPDIR")
        .output()
        .expect("spawn cargo for the guest build");
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let channel = std::fs::read_to_string(guest_dir.join("rust-toolchain.toml"))
            .expect("read the guest's rust-toolchain.toml")
            .lines()
            .find_map(|l| Some(l.strip_prefix("channel = ")?.split('"').nth(1)?.to_owned()))
            .expect("the guest's rust-toolchain.toml names a channel");
        // Only a genuinely-missing target/toolchain is an environment gap
        // worth a skip; every other failure (network, compile error in the
        // guest, WIT drift) is a real failure and must fail loudly. rustup
        // names the toolchain `'<channel>-<host triple>'`, older releases
        // `'<channel>'`.
        let missing_toolchain = stderr.contains("may not be installed")
            || stderr.contains("rustup target add wasm32-wasip2")
            || stderr.lines().any(|l| {
                l.contains(&format!("toolchain '{channel}")) && l.contains("is not installed")
            });
        assert!(
            missing_toolchain,
            "guest build FAILED (not a toolchain gap — this is a real error):\n{stderr}"
        );
        eprintln!("SKIP: wasm32-wasip2 toolchain unavailable:\n{stderr}");
        return None;
    }
    Some(guest_dir.join("target/wasm32-wasip2/release/ferrofin_wasm_hello.wasm"))
}

#[tokio::test]
// One linear flow (build → load → greet/events → analyze → RSS); splitting
// it would scatter the sequence the test proves.
#[allow(clippy::too_many_lines)]
async fn real_guest_loads_runs_and_reports_rss() {
    if std::env::var("FERROFIN_WASM_GUEST_TESTS").as_deref() != Ok("1") {
        eprintln!("SKIP: set FERROFIN_WASM_GUEST_TESTS=1 to build+run the real guest");
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter("ferrofin_wasm=debug")
        .with_test_writer()
        .try_init();

    let Some(artifact) = tokio::task::spawn_blocking(build_guest).await.unwrap() else {
        return; // toolchain unavailable — skipped above with a message
    };

    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(&artifact, dir.path().join("hello.wasm")).unwrap();
    let wasm_size_kib = std::fs::metadata(&artifact).unwrap().len() / 1024;

    let rss_before = rss_kib();
    // The analyze task reports to a loopback listener, so that address alone
    // is allowlisted for the guest's id — exercising the real grant path (the
    // deny path is covered in tests/capabilities.rs).
    let settings = WasmSettings {
        private_http_allow: vec!["3f9a2f60-88f1-4f52-b3f4-6f3a1c2d9e01=127.0.0.1".to_owned()],
        ..WasmSettings::default()
    };
    let host = tokio::task::spawn_blocking({
        let dir = dir.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &settings)
    })
    .await
    .unwrap()
    .unwrap();
    let rss_after_load = rss_kib();

    assert_eq!(host.plugins().len(), 1, "the real guest must load");
    let plugin = &host.plugins()[0];
    assert_eq!(plugin.descriptor.name, "Hello Ferrofin");
    assert_eq!(
        plugin.descriptor.id.to_string(),
        "3f9a2f60-88f1-4f52-b3f4-6f3a1c2d9e01"
    );
    assert_eq!(
        plugin.tasks.len(),
        4,
        "greet, analyze, count and picks advertised"
    );

    // Deliver a couple of events, then run the real task through the real
    // ScheduledTask adapter (enabled-gate + config fetch + actor round-trip).
    let manager: Arc<dyn PluginManager> = Arc::new(EnabledStub(
        br#"{"Greeting":"Integration says hi","ReportUrl":""}"#.to_vec(),
    ));
    let events = ferrofin_core::FerrofinEventManager::new();
    host.subscribe_events(&events, &manager);
    events.publish("PlaybackStart", "{}").await.unwrap();
    events
        .publish(ferrofin_core::library_changed_notifier::ITEMS_CHANGED, "{}")
        .await
        .unwrap();

    // `on-event` must see the saved configuration. Checked before any task
    // runs: another call would leave its own snapshot in the instance.
    let state_file = dir
        .path()
        .join(format!("{}.state.json", plugin.descriptor.id));
    // A user's watch state changed elsewhere, sent last: the event the guest
    // keeps for the check below.
    let user_data: Arc<dyn ferrofin_traits::library::UserDataManager> =
        Arc::new(common::AnnouncingUserData::default());
    host.watch_state_listener(&manager, &user_data)
        .user_data_saved(
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            ferrofin_model::entities::UserDataSaveReason::PlaybackFinished,
        )
        .await
        .unwrap();
    let mut event_config = String::new();
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if let Some(value) =
            ferrofin_wasm::capabilities::get_state(Some(&state_file), "event-config")
        {
            event_config = String::from_utf8_lossy(&value).into_owned();
            break;
        }
    }
    assert!(
        event_config.contains("Integration says hi"),
        "on-event saw config {event_config:?}"
    );

    let tasks = host.scheduled_tasks(&manager);
    let progress = ferrofin_core::TaskProgress::default();
    tasks[0]
        .execute(&progress)
        .await
        .expect("the greet task must succeed");
    // The queue is in order, so the event before the task has been handled.
    let saved = ferrofin_wasm::capabilities::get_state(Some(&state_file), "last-user-data")
        .expect("the guest kept the event");
    let saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved["Reason"], "PlaybackFinished");
    assert_eq!(saved["PlayCount"], 2);
    let rss_after_run = rss_kib();

    // ── E2: the analyze task drives all three capabilities ─────────────
    let segment_store = Arc::new(RecordingSegments::default());
    let library = Arc::new(OneMovieLibrary {
        seen: std::sync::Mutex::new(None),
    });
    let page_rules = common::page_rules();
    host.set_runtime_collaborators(Collaborators {
        page_rules: Arc::clone(&page_rules),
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
        library: library.clone(),
        media_segments: segment_store.clone(),
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let (report_url, report_server) = one_shot_http("200 OK", b"ok");
    let manager_with_report: Arc<dyn PluginManager> = Arc::new(EnabledStub(
        format!(r#"{{"Greeting":"hi","ReportUrl":"{report_url}"}}"#).into_bytes(),
    ));
    let tasks = host.scheduled_tasks(&manager_with_report);
    assert_eq!(tasks.len(), 4, "greet, analyze, count and picks");
    tasks[1]
        .execute(&progress)
        .await
        .expect("analyze must succeed: query-items + write-media-segments + http-fetch");

    // The task in steps: four kinds, each with the canned movie. Its schedule
    // and the greeting's are the plugin's own.
    let counting = ferrofin_core::TaskProgress::default();
    tasks[2].execute(&counting).await.expect("all four steps");
    assert_eq!(counting.reported(), Some(100.0));
    let counted = ferrofin_wasm::capabilities::get_state(Some(&state_file), "item-count");
    assert_eq!(counted.as_deref(), Some(b"4".as_slice()));
    let schedules = tasks.iter().map(|task| task.default_triggers().len());
    assert_eq!(schedules.collect::<Vec<_>>(), [1, 0, 1, 0]);

    // query-items → the canned movie; write-media-segments → provider-scoped
    // replace with one Intro segment, under the loaded producer's Jellyfin
    // provider id (the MD5 of its lower-cased display name).
    let expected_item: uuid::Uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01".parse().unwrap();
    let expected_provider =
        ferrofin_traits::media_segments::media_segment_provider_id("Hello Ferrofin");
    {
        let deleted = segment_store.deleted.lock().unwrap();
        assert_eq!(
            deleted.as_slice(),
            &[(expected_item, expected_provider.clone())]
        );
        let created = segment_store.created.lock().unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].0.item_id, expected_item);
        assert_eq!(created[0].0.end_ticks, 30 * 10_000_000);
        assert_eq!(created[0].1, expected_provider);
    }
    // set-item-links → the link the task put on the pages of movies.
    let rules = page_rules.in_effect().await.expect("the page rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].item_links.len(), 1);
    assert_eq!(
        rules[0].item_links[0].template,
        "https://peach.blender.org/?s={id}"
    );
    // item-details and set-badges → what its file is, on the movie's poster.
    let badges = ferrofin_traits::page_rules::badges_of(&rules, expected_item);
    let texts: Vec<&str> = badges.iter().map(|badge| &*badge.text).collect();
    assert_eq!(texts, ["4K", "HDR"]);
    // http-fetch → the report reached the loopback listener.
    let raw = String::from_utf8_lossy(&report_server.join().unwrap()).into_owned();
    assert!(raw.starts_with("POST /hook"), "report posted: {raw}");
    assert!(raw.contains("analyzed 1 movie(s)"), "report body: {raw}");

    // ── A web request queries as its caller, whatever ran before ────────
    let dispatcher =
        ferrofin_wasm::WasmRequestDispatcher::new(&host, Arc::new(EnabledStub(b"{}".to_vec())));
    let user = uuid::Uuid::from_u128(0xCA11);
    for (who, user_id, is_admin, status, asked_as) in [
        ("an administrator", None, true, 200, Some(None)),
        ("a user", Some(user), false, 200, Some(Some(user))),
        ("nobody", None, false, 403, None),
    ] {
        *library.seen.lock().unwrap() = None;
        let reply = dispatcher
            .handle(
                plugin.descriptor.id,
                ferrofin_traits::plugins::PluginWebRequest {
                    method: "GET".to_owned(),
                    path: "/movies".to_owned(),
                    query: String::new(),
                    headers: vec![],
                    body: None,
                    user_id,
                    is_admin,
                    is_authenticated: is_admin || user_id.is_some(),
                },
            )
            .await
            .unwrap()
            .expect("known plugin");
        assert_eq!(reply.status, status, "{who}");
        let seen = library.seen.lock().unwrap().take();
        assert_eq!(
            seen.map(|query| query.user.map(|u| u.id.clone())),
            asked_as.map(|u| u.map(|u| u.to_string())),
            "{who}"
        );
    }

    // ── The page the guest keeps for administrators ────────────────────
    for (who, is_authenticated, is_admin, answer) in [
        ("nobody", false, false, "unauthorized"),
        ("a user", true, false, "forbidden"),
        ("an administrator", true, true, "204"),
    ] {
        let reply = dispatcher
            .handle(
                plugin.descriptor.id,
                ferrofin_traits::plugins::PluginWebRequest {
                    method: "POST".to_owned(),
                    path: "/count/reset".to_owned(),
                    query: String::new(),
                    headers: vec![],
                    body: None,
                    user_id: None,
                    is_admin,
                    is_authenticated,
                },
            )
            .await;
        let got = match reply {
            Ok(reply) => reply.expect("known plugin").status.to_string(),
            Err(refusal) => refusal.to_string(),
        };
        assert!(got.starts_with(answer), "{who}: {got}");
    }

    // ── The optional `identify` world ──────────────────────────────────
    let search = host.remote_search_providers();
    assert_eq!(search.len(), 1);
    let found = search[0]
        .get_search_results(&ferrofin_traits::providers::RemoteSearchRequest {
            item_kind: ferrofin_model::data::BaseItemKind::Movie,
            search_info: ferrofin_model::providers::ItemLookupInfo {
                name: Some("Bunny".to_owned()),
                ..Default::default()
            },
            by_administrator: true,
            ..Default::default()
        })
        .await
        .expect("the search succeeds");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name.as_deref(), Some("Big Buck Bunny"));
    assert_eq!(found[0].production_year, Some(2008));
    assert_eq!(
        found[0].image_url.as_deref(),
        Some("https://peach.blender.org/wp-content/uploads/bbb-splash.png")
    );
    assert_eq!(found[0].provider_ids.as_ref().unwrap()["HelloDb"], "bbb-1");

    // ── The optional `subtitles`, `lyrics` and `similar` worlds ─────────
    let subtitles = host.subtitle_providers();
    assert_eq!(subtitles.len(), 1);
    let found = subtitles[0]
        .search(&ferrofin_traits::subtitles::SubtitleSearchRequest {
            name: Some("Big Buck Bunny".to_owned()),
            media_path: Some("/movies/Big Buck Bunny/bbb.mkv".to_owned()),
            ..subtitle_request("ger")
        })
        .await
        .expect("the search succeeds");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].provider_name.as_deref(), Some("HelloDb"));
    assert_eq!(found[0].comment.as_deref(), Some("For bbb.mkv"));
    let file = subtitles[0]
        .get_subtitles(found[0].id.as_deref().expect("an id"))
        .await
        .expect("the download succeeds");
    assert_eq!(
        (file.language.as_str(), file.format.as_str()),
        ("ger", "srt")
    );
    assert!(String::from_utf8_lossy(&file.content).contains("Hello from a plugin"));

    let lyrics = host.lyric_providers();
    assert_eq!(lyrics.len(), 1);
    let found = lyrics[0]
        .search(&ferrofin_model::lyrics::LyricSearchRequest {
            song_name: Some("Bunny Song".to_owned()),
            artist_names: Some(vec!["The Rabbits".to_owned()]),
            ..Default::default()
        })
        .await
        .expect("the search succeeds");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].metadata.artist.as_deref(), Some("The Rabbits"));
    let song = lyrics[0]
        .get_lyrics(&found[0].id)
        .await
        .expect("the download succeeds")
        .expect("the song it found");
    assert_eq!(
        (song.format, song.text),
        ("lrc".to_owned(), found[0].lyrics.text.clone())
    );

    let similar = host.similar_providers();
    assert_eq!(similar.len(), 1);
    let seed = common::item_row(
        uuid::Uuid::from_u128(0xB0B),
        "Big Buck Bunny",
        ferrofin_model::data::BaseItemKind::Movie,
    );
    let page = similar[0]
        .similar_items_page(
            &seed,
            &std::collections::HashMap::new(),
            &SimilarItemsQuery::default(),
            1,
        )
        .await;
    let titles: Vec<_> = page
        .references
        .iter()
        .map(|title| (title.provider_name.as_str(), title.provider_id.as_str()))
        .collect();
    assert_eq!(titles, [("Tmdb", "45745"), ("Tmdb", "133701")]);

    // ── E3: the metadata-lookup export through the scanner's seam ──────
    let providers = host.metadata_providers();
    assert_eq!(providers.len(), 1);
    // By the id it gave the film before, under any title.
    let renamed = providers[0]
        .lookup(&ferrofin_traits::providers::DynamicMetadataLookup {
            kind: "Movie".to_owned(),
            name: "Mein Titel".to_owned(),
            provider_ids: vec![("HelloDb".to_owned(), "bbb-1".to_owned())],
            ..Default::default()
        })
        .await
        .expect("lookup succeeds");
    assert!(renamed.is_some(), "the guest reads the item's own ids");
    let offer = providers[0]
        .lookup(&ferrofin_traits::providers::DynamicMetadataLookup {
            item_id: uuid::Uuid::from_u128(0xB0B),
            kind: "Movie".to_owned(),
            name: "Bunny".to_owned(),
            provider_ids: vec![("Imdb".to_owned(), "tt1254207".to_owned())],
            language: "de".to_owned(),
            ..Default::default()
        })
        .await
        .expect("lookup succeeds")
        .expect("the guest recognizes the demo title");
    assert_eq!(offer.production_year, Some(2008));
    assert_eq!(offer.community_rating, Some(7.9));
    assert_eq!(
        offer.genres,
        vec!["Animation".to_owned(), "Short".to_owned()]
    );
    assert_eq!(
        offer.provider_ids,
        vec![("HelloDb".to_owned(), "bbb-1".to_owned())]
    );
    assert!(offer.overview.unwrap_or_default().contains("WASM plugin"));
    assert_eq!(offer.name.as_deref(), Some("Big Buck Bunny"));
    assert_eq!(
        offer.premiere_date,
        Some("2008-04-10T00:00:00Z".parse().unwrap())
    );
    // In the language asked for.
    assert_eq!(
        offer.tagline.as_deref(),
        Some("Ein großer Hase, drei Rüpel.")
    );
    let director = &offer.people[0];
    assert_eq!(
        (director.name.as_str(), director.kind.as_str()),
        ("Sacha Goedegebure", "Director")
    );
    // On the host the example declares, so the server may download it.
    assert_eq!(
        offer.people[1].image_url.as_deref(),
        Some("https://peach.blender.org/wp-content/uploads/bbb-splash.png")
    );
    // The images it offers, of the types it declares.
    let types = [ImageType::Primary, ImageType::Logo, ImageType::Banner];
    assert_eq!(providers[0].image_types("Movie"), types);
    let images = providers[0]
        .images(&ferrofin_traits::providers::DynamicMetadataLookup {
            kind: "Movie".to_owned(),
            name: "Bunny".to_owned(),
            ..Default::default()
        })
        .await
        .expect("the offer succeeds");
    let offered: Vec<_> = images.iter().map(|image| image.type_).collect();
    assert_eq!(offered, types);
    assert_eq!(
        images[1].url.as_deref(),
        Some("https://peach.blender.org/wp-content/uploads/title_anouncement.jpg")
    );
    // An unrecognized item is politely declined.
    let none = providers[0]
        .lookup(&ferrofin_traits::providers::DynamicMetadataLookup {
            kind: "Movie".to_owned(),
            name: "Some Other Film".to_owned(),
            ..Default::default()
        })
        .await
        .expect("lookup succeeds");
    assert!(none.is_none());

    // The first load pays one-time process costs (cranelift, engine, paging
    // wasmtime's code in). Loading a SECOND host with the same artifact
    // isolates an upper bound on the marginal cost of one more plugin (upper
    // because it also duplicates the engine, which real hosts share).
    let dir2 = tempfile::tempdir().unwrap();
    std::fs::copy(&artifact, dir2.path().join("hello-again.wasm")).unwrap();
    let rss_before_second = rss_kib();
    let _host2 = tokio::task::spawn_blocking({
        let dir = dir2.path().to_path_buf();
        move || WasmPluginHost::load(&dir, &WasmSettings::default())
    })
    .await
    .unwrap()
    .unwrap();
    let rss_after_second = rss_kib();

    // The E1 deliverable: measured, printed, compared against the limit.
    println!("== WASM plugin RSS measurement (validates FERROFIN_WASM_MEMORY_LIMIT_MB) ==");
    println!(".wasm artifact size:            {wasm_size_kib} KiB");
    println!(
        "first load (incl. one-time):    {} KiB",
        rss_after_load.saturating_sub(rss_before)
    );
    println!(
        "after first task run:           {} KiB (total since before load)",
        rss_after_run.saturating_sub(rss_before)
    );
    println!(
        "second host, same plugin:       {} KiB (upper bound on marginal per-plugin cost)",
        rss_after_second.saturating_sub(rss_before_second)
    );
    println!(
        "configured memory limit:        {} MiB",
        WasmSettings::default().memory_limit_mb
    );
}

/// Every field of an item reaches a plugin built with the ordinary toolchain:
/// of a movie, of an episode file that holds two episodes, and of a song, each
/// with the cast, the images and the two file versions the projection gives.
#[tokio::test(flavor = "multi_thread")]
// The items, then what each must show: splitting it would hide which is which.
#[allow(clippy::too_many_lines)]
async fn a_real_guest_reads_every_field_of_an_item() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::library::UserManager as _;
    use ferrofin_traits::persistence::ItemPersistenceService as _;
    let Some(host) = loaded_guest().await else {
        return;
    };

    let [movie, episode, song, series, season, shelf, folders, root] =
        [11, 12, 13, 14, 15, 16, 17, 18].map(uuid::Uuid::from_u128);
    let db = ferrofin_db::test_support::test_db().await;
    let id = |id: uuid::Uuid| Some(ferrofin_db::store::guid_to_db(id));
    let folder = |own: uuid::Uuid, kind, parent| BaseItemEntity {
        is_folder: true,
        parent_id: parent,
        ..common::item_row(own, "Folder", kind)
    };
    let mut rows = [
        folder(root, BaseItemKind::AggregateFolder, None),
        folder(folders, BaseItemKind::UserRootFolder, None),
        folder(shelf, BaseItemKind::CollectionFolder, id(folders)),
        BaseItemEntity {
            media_type: Some("Video".to_owned()),
            overview: Some("A heist.".to_owned()),
            tagline: Some("A Los Angeles crime saga".to_owned()),
            official_rating: Some("R".to_owned()),
            critic_rating: Some(87.0),
            original_title: Some("Heat!".to_owned()),
            sort_name: Some("heat".to_owned()),
            studios: Some("Regency|Forward Pass".to_owned()),
            tags: Some("heist|los angeles".to_owned()),
            ..common::item_row(movie, "Heat", BaseItemKind::Movie)
        },
        BaseItemEntity {
            index_number: Some(4),
            parent_index_number: Some(1),
            data: Some(r#"{"IndexNumberEnd":5}"#.to_owned()),
            series_id: id(series),
            series_name: Some("Lost".to_owned()),
            season_id: id(season),
            season_name: Some("Season 1".to_owned()),
            episode_title: Some("Walkabout".to_owned()),
            is_virtual_item: true,
            ..common::item_row(episode, "Walkabout", BaseItemKind::Episode)
        },
        BaseItemEntity {
            artists: Some("Moby".to_owned()),
            album_artists: Some("Various Artists".to_owned()),
            album: Some("Heat OST".to_owned()),
            ..common::item_row(song, "New Dawn Fades", BaseItemKind::Audio)
        },
    ];
    for item in &mut rows[3..] {
        item.parent_id = id(shelf);
        item.top_parent_id = id(shelf);
    }
    let roots = ferrofin_core::RootFolderIds {
        user_root: folders,
        aggregate: root,
    };
    let library = common::persisted_library(&db, &rows, Some(roots)).await;
    let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db.clone()));
    let user = users.create_user("viewer").await.unwrap();
    let user = user.id.parse().ok();
    ferrofin_core::FerrofinItemPersistenceService::new(db)
        .replace_provider_ids(movie, &[("Tmdb".to_owned(), "949".to_owned())])
        .await
        .unwrap();
    host.set_runtime_collaborators(Collaborators {
        library,
        users,
        ..common::armed(tokio::runtime::Handle::current())
    });

    let page = async |item: uuid::Uuid, user_id: Option<uuid::Uuid>| {
        let (status, text) = get(&host, "/item", &format!("id={item}"), user_id).await;
        // On one line, as the pretty form breaks a value over several.
        let words = text.split_whitespace().collect::<Vec<_>>();
        (status, words.join(" "))
    };

    // What the summary says of each, then what every item's details hold.
    let details = [
        r#"people: [ ItemPerson { name: "Kristen Wiig", role: None, kind: "Actor", }, ]"#,
        r#"chapters: [ ItemChapter { name: Some( "The heist", ), start-ticks: 600000000, image-tag: Some( "c1", ), }, ]"#,
        r#"image-tags: [ ( "Backdrop", "b2", ), ( "Backdrop", "b1", ), ( "Primary", "p1", ), ]"#,
        r#"ItemVersion { container: Some( "mkv", ), size: Some( 7000000000, ), bitrate: Some( 9000000, )"#,
        r#"ItemStream { kind: "Video", codec: Some( "hevc", ), language: Some( "eng", ), width: Some( 3840, ), height: Some( 2160, ), video-range: Some( "HDR10", ), channels: None, audio-profile: None, }"#,
        r#"channels: Some( 8, ), audio-profile: Some( "Dolby TrueHD + Dolby Atmos", ), }"#,
        r#"ItemStream { kind: "Subtitle", codec: Some( "srt", )"#,
    ];
    let cases: [(uuid::Uuid, &[&str]); 3] = [
        (
            movie,
            &[
                r#"media-type: Some( "Video", ), overview: Some( "A heist.", ), tagline: Some( "A Los Angeles crime saga", )"#,
                r#"official-rating: Some( "R", ), critic-rating: Some( 87.0, ), original-title: Some( "Heat!", ), sort-name: Some( "heat", )"#,
                r#"studios: [ "Regency", "Forward Pass", ]"#,
                r#"tags: [ "heist", "los angeles", ], provider-ids: [ ( "Tmdb", "949", ), ]"#,
                "is-missing: false",
            ],
        ),
        (
            episode,
            &[
                "index-number: Some( 4, ), index-number-end: Some( 5, ), parent-index-number: Some( 1, )",
                r#"series-id: Some( "00000000-0000-0000-0000-00000000000e", ), series-name: Some( "Lost", )"#,
                r#"season-id: Some( "00000000-0000-0000-0000-00000000000f", ), season-name: Some( "Season 1", )"#,
                r#"episode-title: Some( "Walkabout", ), is-missing: true"#,
            ],
        ),
        (
            song,
            &[
                r#"artists: [ "Moby", ], album-artists: [ "Various Artists", ], album: Some( "Heat OST", )"#,
            ],
        ),
    ];
    for (item, summary) in cases {
        // The user's own watch state, and nobody's for an administrator's key.
        for (user, watched) in [
            (
                user,
                r#"play-count: Some( 2, ), last-played-date: Some( "2026-12-24T20:15:00+00:00", ), likes: Some( false, ),"#,
            ),
            (
                None,
                "play-count: None, last-played-date: None, likes: None,",
            ),
        ] {
            let (status, text) = page(item, user).await;
            assert_eq!(status, 200, "{text}");
            for part in summary.iter().chain(&details).chain([&watched]) {
                assert!(text.contains(part), "{part} is not in {text}");
            }
            let details = text.split("ItemDetail").nth(1).unwrap();
            assert!(
                !details.contains("Secret cut"),
                "a file or its name: {details}"
            );
        }
    }
    let (status, _) = page(uuid::Uuid::from_u128(0xdead), user).await;
    assert_eq!(status, 404);
}

/// A similar-items manager that asks the plugin's own `similar` world before it
/// answers, as the server's does where the plugin is ticked, and counts the
/// times that took as long as a page waits.
struct AsksThePluginFirst {
    plugin: Arc<dyn ferrofin_traits::library::RemoteSimilarItemsProvider>,
    waited: Arc<std::sync::atomic::AtomicUsize>,
    inner: ferrofin_core::FerrofinSimilarItemsManager,
}

#[async_trait::async_trait]
#[allow(clippy::unimplemented)]
impl ferrofin_traits::library::SimilarItemsManager for AsksThePluginFirst {
    async fn get_similar_items(
        &self,
        item_id: uuid::Uuid,
        exclude_artist_ids: &[uuid::Uuid],
        user_id: Option<uuid::Uuid>,
        dto_options: &ferrofin_traits::options::DtoOptions,
        limit: Option<i32>,
    ) -> Result<Option<Vec<BaseItemEntity>>, ferrofin_traits::error::ServiceError> {
        let seed = common::item_row(item_id, "", ferrofin_model::data::BaseItemKind::Movie);
        let (ids, query) = (
            std::collections::HashMap::new(),
            SimilarItemsQuery::default(),
        );
        let started = std::time::Instant::now();
        self.plugin.similar_items_page(&seed, &ids, &query, 1).await;
        if started.elapsed() >= std::time::Duration::from_secs(2) {
            self.waited
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.inner
            .get_similar_items(item_id, exclude_artist_ids, user_id, dto_options, limit)
            .await
    }

    async fn get_movie_recommendations(
        &self,
        _user_id: Option<uuid::Uuid>,
        _parent_id: uuid::Uuid,
        _category_limit: i32,
        _item_limit: i32,
        _dto_options: &ferrofin_traits::options::DtoOptions,
    ) -> Result<
        Vec<ferrofin_traits::library::SimilarItemsRecommendation>,
        ferrofin_traits::error::ServiceError,
    > {
        unimplemented!("stub")
    }
}

/// A page of the reference plugin shows what surrounds a film: its segments,
/// lyrics and poster, the collection and playlist it is in, what is similar and
/// the libraries. A film above the user's limit is missing from each list and
/// its total, a stranger's playlist is in none, and an administrator's key finds
/// the film but not the playlist. While the plugin asks what is similar, it is
/// not asked itself: it would wait for its own answer.
#[tokio::test(flavor = "multi_thread")]
// One film with everything around it: splitting it would build it twice.
#[allow(clippy::too_many_lines)]
async fn a_real_guest_reads_what_surrounds_an_item() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::library::UserManager as _;
    use ferrofin_traits::persistence::{ItemPersistenceService as _, LinkedChildrenService as _};
    let Some(host) = loaded_guest().await else {
        return;
    };

    let [
        root,
        folders,
        shelf,
        heat,
        ronin,
        casino,
        crime,
        evening,
        private,
    ] = [11, 12, 13, 14, 15, 16, 17, 18, 19].map(uuid::Uuid::from_u128);
    let db = ferrofin_db::test_support::test_db().await;
    let id = |id: uuid::Uuid| Some(ferrofin_db::store::guid_to_db(id));
    let folder = |own: uuid::Uuid, name: &str, kind, parent| BaseItemEntity {
        is_folder: true,
        parent_id: parent,
        ..common::item_row(own, name, kind)
    };
    let movie = |own: uuid::Uuid, name: &str, rating| BaseItemEntity {
        parent_id: id(shelf),
        top_parent_id: id(shelf),
        inherited_parental_rating_value: Some(rating),
        official_rating: Some(if rating > 0 { "R" } else { "G" }.to_owned()),
        ..common::item_row(own, name, BaseItemKind::Movie)
    };
    let playlist = |own: uuid::Uuid, name: &str, open: bool| BaseItemEntity {
        path: Some(format!("/data/playlists/{name}")),
        data: Some(format!(
            r#"{{"OwnerUserId":"{}","OpenAccess":{open}}}"#,
            uuid::Uuid::from_u128(0x57a9)
        )),
        ..folder(own, name, BaseItemKind::Playlist, id(folders))
    };
    let rows = [
        folder(root, "root", BaseItemKind::AggregateFolder, None),
        folder(folders, "Media", BaseItemKind::UserRootFolder, None),
        folder(shelf, "Films", BaseItemKind::CollectionFolder, id(folders)),
        movie(heat, "Heat", 0),
        movie(ronin, "Ronin", 0),
        movie(casino, "Casino", 17),
        // Sorted by another name than it shows.
        BaseItemEntity {
            sort_name: Some("films of crime".to_owned()),
            ..folder(crime, "Crime", BaseItemKind::BoxSet, id(folders))
        },
        playlist(evening, "Evening", true),
        playlist(private, "Private", false),
    ];
    let roots = ferrofin_core::RootFolderIds {
        user_root: folders,
        aggregate: root,
    };
    let library = common::persisted_library(&db, &rows, Some(roots)).await;
    let items = ferrofin_core::FerrofinItemPersistenceService::new(db.clone());
    for film in [heat, ronin, casino] {
        items.set_ancestors(film, &[shelf, root]).await.unwrap();
        let genre = (
            i32::from(ferrofin_db::enums::ItemValueType::Genre),
            "Crime".to_owned(),
        );
        items.save_item_values(film, &[genre]).await.unwrap();
    }
    let pictures = tempfile::tempdir().unwrap();
    let poster = pictures.path().join("poster.png");
    image::RgbImage::new(600, 900).save(&poster).unwrap();
    let poster = ferrofin_traits::options::ItemImageInfo {
        path: poster.to_string_lossy().into_owned(),
        image_type: ferrofin_model::entities::ImageType::Primary,
        date_modified: chrono::DateTime::UNIX_EPOCH,
        width: 600,
        height: 900,
        blur_hash: None,
    };
    items.save_item_images(heat, &[poster]).await.unwrap();
    let links = ferrofin_core::FerrofinLinkedChildrenService::new(db.clone());
    for (container, member) in [
        (crime, casino),
        (crime, heat),
        (evening, ronin),
        (evening, heat),
        (evening, casino),
        (private, heat),
    ] {
        links
            .upsert_linked_child(container, member, 0)
            .await
            .unwrap();
    }
    let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db.clone()));
    let mut user = users.create_user("viewer").await.unwrap();
    user.max_parental_rating_score = Some(10);
    users.update_user(&user).await.unwrap();
    let lyrics = common::StubLyrics::default();
    *lyrics.stored.lock().unwrap() = Some(ferrofin_model::lyrics::LyricDto {
        lyrics: vec![ferrofin_model::lyrics::LyricLine {
            text: "New dawn".to_owned(),
            start: Some(10_000_000),
            ..Default::default()
        }],
        ..Default::default()
    });
    let repository = ferrofin_core::FerrofinItemRepository::new(
        db.clone(),
        Arc::new(ferrofin_core::ItemTypeLookup::new()),
    );
    let waited = Arc::default();
    host.set_runtime_collaborators(Collaborators {
        library,
        users,
        lyrics: Arc::new(lyrics),
        linked_children: Arc::new(links),
        similar_items: Arc::new(AsksThePluginFirst {
            plugin: host.similar_providers().remove(0),
            waited: Arc::clone(&waited),
            inner: ferrofin_core::FerrofinSimilarItemsManager::new(
                db,
                Arc::new(repository.with_root_ids(roots)),
            ),
        }),
        images: common::image_processor(&pictures.path().join("cache")),
        ..common::armed(tokio::runtime::Handle::current())
    });

    let page = async |item: uuid::Uuid, user_id: Option<uuid::Uuid>| {
        get(&host, "/around", &format!("id={item}"), user_id).await
    };
    let own = |lists: &str| {
        format!(
            "Intro 50000000-900000000\nSome(10000000) New dawn\nin Some(2)\n{lists}\n\
             library Films Some(\"movies\")\nposter [ff, d8, ff]\n"
        )
    };
    let user = user.id.parse().ok();
    let (status, text) = page(heat, user).await;
    assert_eq!(status, 200, "{text}");
    let lists = "Evening Some(2): Ronin, Heat\nCrime Some(1): Heat\nsimilar: Ronin";
    assert_eq!(text, own(lists));
    assert_eq!(page(casino, user).await.0, 404, "above their limit");
    assert_eq!(page(private, user).await.0, 404, "a stranger's playlist");

    // An administrator's key.
    let (_, text) = page(heat, None).await;
    assert!(
        text.contains("in Some(2)\nEvening Some(3): Ronin, Heat, Casino\n")
            && text.contains("Crime Some(2): Casino, Heat\nsimilar: ")
            && !text.contains("Private"),
        "{text}"
    );
    assert_eq!(waited.load(std::sync::atomic::Ordering::Relaxed), 0);
}

/// A page of the reference plugin tells an administrator's key who is on the
/// server and what they play, and a user only about themselves.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_guest_tells_who_is_on_the_server() {
    use ferrofin_model::dto::{BaseItemDto, SessionInfoDto};
    use ferrofin_traits::library::UserManager as _;
    let Some(host) = loaded_guest().await else {
        return;
    };

    let film = uuid::Uuid::from_u128(2);
    let db = ferrofin_db::test_support::test_db().await;
    let rows = [common::item_row(
        film,
        "Heat",
        ferrofin_model::data::BaseItemKind::Movie,
    )];
    let library = common::persisted_library(&db, &rows, None).await;
    let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db));
    let mut sessions = Vec::new();
    for name in ["ada", "ben"] {
        let mut user = users.create_user(name).await.unwrap();
        user.max_parental_rating_score = Some(10);
        users.update_user(&user).await.unwrap();
        sessions.push(SessionInfoDto {
            user_id: user.id.parse().unwrap(),
            user_name: Some(name.to_owned()),
            client: Some(format!("{name}'s tv")),
            now_playing_item: Some(BaseItemDto {
                id: film,
                name: Some("Heat".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    let ada = sessions[0].user_id;
    host.set_runtime_collaborators(Collaborators {
        library,
        users,
        sessions: Arc::new(common::StubSessions(
            sessions,
            common::SentMessages::default(),
        )),
        ..common::armed(tokio::runtime::Handle::current())
    });

    let (status, text) = get(&host, "/people", "", Some(ada)).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        text,
        "limits: libraries false, rating Some(10), sub-rating None, unrated [], tags false\n\
         user ada admin false disabled false\n\
         ada plays Heat on ada's tv at None paused false converted false\n"
    );
    let (_, text) = get(&host, "/people", "", None).await;
    assert_eq!(
        text,
        "limits: libraries false, rating None, sub-rating None, unrated [], tags false\n\
         user ada admin false disabled false\n\
         user ben admin false disabled false\n\
         ada plays Heat on ada's tv at None paused false converted false\n\
         ben plays Heat on ben's tv at None paused false converted false\n"
    );
}

/// A page of the reference plugin records what the person asking watched, and
/// tells them on their own devices.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_guest_records_what_was_watched_and_says_so() {
    use ferrofin_model::dto::SessionInfoDto;
    use ferrofin_traits::library::{UserDataManager as _, UserManager as _};
    let Some(host) = loaded_guest().await else {
        return;
    };

    let film = uuid::Uuid::from_u128(2);
    let db = ferrofin_db::test_support::test_db().await;
    let row = common::item_row(film, "Heat", ferrofin_model::data::BaseItemKind::Movie);
    let library = common::persisted_library(&db, &[row], None).await;
    let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db.clone()));
    let config = common::server_configuration().await;
    let user_data = Arc::new(ferrofin_core::FerrofinUserDataManager::new(db, config));
    let (mut people, mut sessions) = (Vec::new(), Vec::new());
    for name in ["ada", "ben"] {
        let id = users.create_user(name).await.unwrap().id;
        people.push(id.parse::<uuid::Uuid>().unwrap());
        sessions.push(SessionInfoDto {
            id: Some(format!("{name}'s tv")),
            user_id: id.parse().unwrap(),
            supports_remote_control: true,
            supported_commands: vec![ferrofin_model::session::GeneralCommandType::DisplayMessage],
            ..Default::default()
        });
    }
    let sent = common::SentMessages::default();
    host.set_runtime_collaborators(Collaborators {
        library,
        users,
        user_data: user_data.clone(),
        sessions: Arc::new(common::StubSessions(sessions, Arc::clone(&sent))),
        ..common::armed(tokio::runtime::Handle::current())
    });

    let on = |day: &str| format!("id={film}&on={day}");
    let ada = Some(people[0]);
    let refused = (403, r#"{"error":"not recorded"}"#.to_owned());
    for (query, user) in [
        (on("2999-01-01"), ada),
        (on("2025-03-01"), None),
        (on("2025-03-01").replace("id=0", "id=1"), ada),
    ] {
        let answer = ask("POST", &host, "/seen", &query, user).await;
        assert_eq!(answer, refused, "{query}");
    }
    assert_eq!(*sent.lock().unwrap(), []);

    let answer = ask("POST", &host, "/seen", &on("2025-03-01"), ada).await;
    assert_eq!(answer, (200, r#"{"devices":1}"#.to_owned()));
    let mut stored = Vec::new();
    for person in people {
        let of = user_data.get_user_data_dto(film, person).await.unwrap();
        let of = of.unwrap();
        let day = of.last_played_date.map(|day| day.to_rfc3339());
        stored.push((of.played, of.play_count, day, of.likes));
    }
    let day = "2025-03-01T00:00:00+00:00".to_owned();
    assert_eq!(stored[0], (true, 1, Some(day), Some(true)));
    assert_eq!(stored[1], (false, 0, None, None));
    let messages = std::mem::take(&mut *sent.lock().unwrap());
    let [(device, message)] = &messages[..] else {
        panic!("one message: {messages:?}")
    };
    assert_eq!(device, "ada's tv");
    let name = &host.plugins()[0].descriptor.name;
    assert_eq!(message.header, Some(format!("{name}: Recorded")));
    assert_eq!(message.text, format!("{name}: It is marked as watched"));

    // A plugin that crashes starts anew, but not its 30 messages a minute.
    let dispatcher =
        ferrofin_wasm::WasmRequestDispatcher::new(&host, Arc::new(EnabledStub(b"{}".to_vec())));
    let too_big = ferrofin_traits::plugins::PluginWebRequest {
        method: "GET".to_owned(),
        path: "/hello".to_owned(),
        query: "x".repeat(200 << 20),
        headers: vec![],
        body: None,
        user_id: ada,
        is_admin: false,
        is_authenticated: true,
    };
    let crash = dispatcher.handle(host.plugins()[0].descriptor.id, too_big);
    crash.await.unwrap_err();
    let mut told = 0;
    while ask("POST", &host, "/seen", &on("2025-03-01"), ada).await.0 == 200 {
        told += 1;
    }
    assert_eq!(told, 29);
}

/// The reference plugin hides what somebody names from them, and shows it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_guest_hides_what_its_viewer_has_not_seen() {
    use ferrofin_traits::page_rules::{HiddenDetails, HiddenItems};
    let Some(host) = loaded_guest().await else {
        return;
    };
    let store = common::page_rules();
    host.set_runtime_collaborators(Collaborators {
        page_rules: Arc::clone(&store),
        ..common::armed(tokio::runtime::Handle::current())
    });
    let (ada, series) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
    let hidden = async || {
        let rules = store.in_effect().await.unwrap();
        rules.first().map(|rules| rules.hidden.clone())
    };
    let named = format!("id={series}");
    // Nobody signed in, and nothing that is an item.
    assert_eq!(ask("POST", &host, "/hide", &named, None).await.0, 403);
    assert_eq!(ask("POST", &host, "/hide", "id=x", Some(ada)).await.0, 403);
    assert_eq!(hidden().await, None);

    assert_eq!(ask("POST", &host, "/hide", &named, Some(ada)).await.0, 204);
    let all = HiddenDetails {
        title: true,
        description: true,
        cast: true,
        chapters: true,
        images: true,
    };
    let rules = Arc::new(HiddenItems::from([(series, all)]));
    assert_eq!(hidden().await, Some([(ada, rules)].into()));
    assert_eq!(ask("POST", &host, "/hide", "", Some(ada)).await.0, 204);
    assert_eq!(hidden().await, None);
}

/// The reference plugin keeps a playlist for whoever asks, and in a task a
/// collection with a tag on what is in it, until somebody deletes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_guest_keeps_lists_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let Some(host) = loaded_guest_in(dir.path()).await else {
        return;
    };
    let server = lists::Server::start().await;
    let activity = Arc::new(common::RecordingActivity::default());
    host.set_runtime_collaborators(Collaborators {
        activity: activity.clone(),
        ..server.collaborators()
    });
    let (a, b, c) = (server.a, server.b, server.c);

    let viewer = Some(server.viewer);
    let keep = async |ids: &[uuid::Uuid]| {
        let ids: Vec<_> = ids.iter().map(uuid::Uuid::to_string).collect();
        let query = format!("ids={}", ids.join(","));
        let (status, answer) = ask("POST", &host, "/playlist", &query, viewer).await;
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        (status, answer["playlist"].as_str().map(str::to_owned))
    };
    // Not with what they may not open.
    assert_eq!(keep(&[a, c]).await, (403, None));
    let list = keep(&[b, a]).await.1.unwrap();
    assert_eq!(server.members(&list).await, [b, a]);
    assert_eq!(keep(&[a, b, a]).await, (200, Some(list.clone())));
    assert_eq!(server.members(&list).await, [a, b, a]);
    server.delete(&list).await;
    let again = keep(&[b]).await.1.unwrap();
    assert_eq!(server.members(&again).await, [b]);
    for status in [204, 403] {
        let answer = ask("DELETE", &host, "/playlist", "", viewer).await;
        assert_eq!(answer.0, status);
        assert!(server.row(&again).await.is_none());
    }

    let manager: Arc<dyn PluginManager> = Arc::new(EnabledStub(b"{}".to_vec()));
    let picks = &host.scheduled_tasks(&manager)[3];
    let run = async || {
        let progress = ferrofin_core::TaskProgress::default();
        picks.execute(&progress).await.expect("the picks task");
    };
    run().await;
    let lines = std::mem::take(&mut *activity.0.lock().unwrap());
    let [made] = &lines[..] else {
        panic!("one line: {lines:?}")
    };
    assert_eq!(made.name, "Hello Ferrofin: Made a collection");
    let state = format!("{}.state.json", host.plugins()[0].descriptor.id);
    let state = dir.path().join(state);
    let collection = ferrofin_wasm::capabilities::get_state(Some(&state), "picks").unwrap();
    let collection = String::from_utf8(collection).unwrap();
    let held = server.members(&collection).await;
    assert_eq!(held.len(), 3);
    let row = server.row(&collection).await.unwrap();
    assert_eq!(row.overview.as_deref(), Some("The newest movies."));
    assert_eq!(row.forced_sort_name.as_deref(), Some("0 Hello picks"));
    let folder = std::fs::read_dir(row.path.unwrap()).unwrap();
    assert_eq!(folder.count(), 1, "the poster");
    for movie in [a, b, c] {
        assert_eq!(server.tags(movie).await.as_deref(), Some("Hello pick"));
    }
    run().await;
    assert_eq!(server.members(&collection).await, held);
    // Without a movie the plugin deletes it itself, and makes it again later.
    let film = r#"UPDATE "BaseItems" SET "Type" = 'MediaBrowser.Controller.Entities.Movies.Movie' WHERE "Id" = ?1"#;
    let other = r#"UPDATE "BaseItems" SET "Type" = 'MediaBrowser.Controller.Entities.Video' WHERE "Id" = ?1"#;
    for (kind, there) in [(other, false), (film, true)] {
        for movie in [a, b, c] {
            server.set(kind, &movie.to_string()).await;
        }
        run().await;
        assert_eq!(server.row(&collection).await.is_some(), there);
    }
    assert_eq!(activity.0.lock().unwrap().drain(..).len(), 1);

    // Deleted by a user, it stays so, and the tag goes.
    server.delete(&collection).await;
    for _ in 0..2 {
        run().await;
        assert!(server.row(&collection).await.is_none());
        for movie in [a, b, c] {
            assert_eq!(server.tags(movie).await.unwrap_or_default(), "");
        }
    }
    // Nor does it come back with the first movie after there was none.
    for kind in [other, film] {
        for movie in [a, b, c] {
            server.set(kind, &movie.to_string()).await;
        }
        run().await;
        assert!(server.row(&collection).await.is_none());
    }
    assert!(activity.0.lock().unwrap().is_empty());
}

/// A page of the reference plugin lists a series' episodes by season and
/// number, more than one call returns, for the user who opened it: with no API
/// key and no private address allowed. Episodes above their limit are neither
/// listed nor counted, and nobody else's series has any.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_guest_pages_through_a_series_for_a_user() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::library::UserManager as _;
    use ferrofin_traits::persistence::ItemPersistenceService as _;
    let Some(host) = loaded_guest().await else {
        return;
    };

    let [root, folders, shelf, series, season] = [11, 12, 13, 14, 15].map(uuid::Uuid::from_u128);
    let db = ferrofin_db::test_support::test_db().await;
    let id = |id: uuid::Uuid| Some(ferrofin_db::store::guid_to_db(id));
    let folder = |own: uuid::Uuid, kind, parent| BaseItemEntity {
        is_folder: true,
        parent_id: parent,
        top_parent_id: id(shelf),
        ..common::item_row(own, "Folder", kind)
    };
    let mut rows = vec![
        folder(root, BaseItemKind::AggregateFolder, None),
        folder(folders, BaseItemKind::UserRootFolder, None),
        folder(shelf, BaseItemKind::CollectionFolder, id(folders)),
        folder(series, BaseItemKind::Series, id(shelf)),
        folder(season, BaseItemKind::Season, id(series)),
    ];
    rows.extend((1..=250).map(|number| BaseItemEntity {
        index_number: Some(number),
        parent_index_number: Some(2),
        sort_name: Some(format!("{number:04}")),
        parent_id: id(season),
        top_parent_id: id(shelf),
        // Every tenth is above the user's limit.
        inherited_parental_rating_value: Some(if number % 10 == 0 { 17 } else { 0 }),
        official_rating: Some(if number % 10 == 0 { "R" } else { "G" }.to_owned()),
        ..common::item_row(
            uuid::Uuid::from_u128(1_000 + u128::from(number.unsigned_abs())),
            &format!("Episode {number}"),
            BaseItemKind::Episode,
        )
    }));
    let roots = ferrofin_core::RootFolderIds {
        user_root: folders,
        aggregate: root,
    };
    let library = common::persisted_library(&db, &rows, Some(roots)).await;
    let items = ferrofin_core::FerrofinItemPersistenceService::new(db.clone());
    for episode in &rows[5..] {
        let above = [season, series, shelf, root];
        let written = items.set_ancestors(episode.id.parse().unwrap(), &above);
        written.await.unwrap();
    }
    let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db));
    let mut user = users.create_user("viewer").await.unwrap();
    user.max_parental_rating_score = Some(10);
    users.update_user(&user).await.unwrap();
    host.set_runtime_collaborators(Collaborators {
        library,
        users,
        ..common::armed(tokio::runtime::Handle::current())
    });

    let listed = |numbers: &mut dyn Iterator<Item = i64>| {
        let lines: Vec<String> = numbers.map(|n| format!("S2E{n} Episode {n}\n")).collect();
        format!("{} episodes\n{}", lines.len(), lines.concat())
    };
    let query = format!("series={series}");
    let (status, text) = get(&host, "/episodes", &query, user.id.parse().ok()).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(text, listed(&mut (1..=250).filter(|n| n % 10 != 0)));
    // An administrator's key.
    let (_, text) = get(&host, "/episodes", &query, None).await;
    assert_eq!(text, listed(&mut (1..=250)));
    let other = format!("series={}", uuid::Uuid::from_u128(0xdead));
    let (_, text) = get(&host, "/episodes", &other, user.id.parse().ok()).await;
    assert_eq!(text, "0 episodes\n");
}
