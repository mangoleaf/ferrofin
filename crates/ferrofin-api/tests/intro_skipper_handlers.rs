//! Handler tests for the Intro Skipper extension routes that do not depend on
//! the (94-method) `LibraryManager` — the segment/task/branding/plugin surface.
//! Library-backed routes (timestamps, season episodes) are exercised end-to-end
//! against a running server; here we drive the rest through a fake `AppState`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrofin_api::create_router;
use ferrofin_api::state::AppState;
use ferrofin_api::test_support::{
    AuthedAuthService, FakeActivity, FakeApiKeys, FakeAppHost, FakeAuthContext,
    FakeClientEventLogger, FakeCollections, FakeDevices, FakeDisplayPreferences, FakeDto,
    FakeFileSystem, FakeLibrary, FakeLocalization, FakeLyrics, FakeMediaSources, FakeMusic,
    FakePaths, FakePlaylists, FakeProviders, FakeSearch, FakeSessions, FakeSimilarItems,
    FakeSubtitles, FakeSystem, FakeTrickplay, FakeTvSeries, FakeUserData, FakeUserViews, FakeUsers,
    FixedAuth,
};
use ferrofin_model::branding::BrandingOptions;
use ferrofin_model::configuration::ServerConfiguration;
use ferrofin_model::intro_skipper::{AnalysisMode as Mode, AnalyzerAction as Action};
use ferrofin_model::media_segments::{MediaSegmentDto, MediaSegmentType};
use ferrofin_model::tasks::{TaskInfo, TaskState};
use ferrofin_model::updates::{PackageInfo, RepositoryInfo};
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::DisplayedSeason;
use ferrofin_traits::media_segments::{MediaSegmentManager, MediaSegmentProviderInfo};
use ferrofin_traits::plugins::{PluginDescriptor, PluginImage, PluginManager};
use ferrofin_traits::system::ServerApplicationPaths;
use ferrofin_traits::tasks::TaskManager;
use tower::ServiceExt;
use uuid::Uuid;

const INTRO_SKIPPER_ID: Uuid = Uuid::from_u128(0xc83d_86bb_a1e0_4c35_a113_e210_1cf4_ee6b);

// --- Minimal working fakes for the four small managers the routes touch ------

/// In-memory media-segment store: enough of the trait for erase to work.
/// While `failing` is set, its deletes fail, so a publish does too.
#[derive(Default)]
struct MemSegments {
    rows: Mutex<Vec<(String, MediaSegmentDto)>>,
    failing: std::sync::atomic::AtomicBool,
}

impl MemSegments {
    fn fail(&self) -> Result<(), ServiceError> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ServiceError::backend("media segments are down"));
        }
        Ok(())
    }
}

#[async_trait]
impl MediaSegmentManager for MemSegments {
    async fn is_type_supported(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
        Ok(true)
    }
    async fn create_segment(
        &self,
        segment: &MediaSegmentDto,
        provider: &str,
    ) -> Result<MediaSegmentDto, ServiceError> {
        let mut dto = segment.clone();
        // The real manager keeps an id it is given (the plugin publishes under
        // its segments' ids) and draws one for a nil id.
        if dto.id.is_nil() {
            dto.id = Uuid::new_v4();
        }
        self.rows
            .lock()
            .unwrap()
            .push((provider.to_owned(), dto.clone()));
        Ok(dto)
    }
    async fn delete_segment(&self, segment_id: Uuid) -> Result<(), ServiceError> {
        self.fail()?;
        self.rows
            .lock()
            .unwrap()
            .retain(|(_, s)| s.id != segment_id);
        Ok(())
    }
    async fn delete_segments(&self, item_id: Uuid) -> Result<(), ServiceError> {
        self.rows
            .lock()
            .unwrap()
            .retain(|(_, s)| s.item_id != item_id);
        Ok(())
    }
    async fn delete_provider_segments(
        &self,
        item_id: Uuid,
        provider: &str,
        type_filter: Option<MediaSegmentType>,
    ) -> Result<(), ServiceError> {
        self.fail()?;
        self.rows.lock().unwrap().retain(|(p, s)| {
            !(s.item_id == item_id && p == provider && type_filter.is_none_or(|t| t == s.type_))
        });
        Ok(())
    }
    async fn delete_all_provider_segments(
        &self,
        provider: &str,
        type_filter: Option<MediaSegmentType>,
    ) -> Result<(), ServiceError> {
        self.rows
            .lock()
            .unwrap()
            .retain(|(p, s)| !(p == provider && type_filter.is_none_or(|t| t == s.type_)));
        Ok(())
    }
    async fn get_segments(
        &self,
        item_id: Uuid,
        type_filter: Option<&[MediaSegmentType]>,
        _by_provider: bool,
    ) -> Result<Vec<MediaSegmentDto>, ServiceError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| s.item_id == item_id)
            .filter(|(_, s)| type_filter.is_none_or(|ts| ts.contains(&s.type_)))
            .map(|(_, s)| s.clone())
            .collect())
    }
    async fn get_producer_segments(
        &self,
        item_id: Uuid,
        provider: &str,
    ) -> Result<Vec<MediaSegmentDto>, ServiceError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, s)| p == provider && s.item_id == item_id)
            .map(|(_, s)| s.clone())
            .collect())
    }
    async fn has_segments(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .any(|(_, s)| s.item_id == item_id))
    }
    async fn get_supported_providers(
        &self,
        _item_id: Uuid,
    ) -> Result<Vec<MediaSegmentProviderInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// A task manager whose detection task reports a fixed running state.
struct MemTasks {
    running: bool,
    started: Mutex<Vec<String>>,
}

#[async_trait]
impl TaskManager for MemTasks {
    async fn get_tasks(&self) -> Result<Vec<TaskInfo>, ServiceError> {
        let mut tasks = Vec::new();
        for key in ["RefreshLibrary", "IntroSkipperDetectSegmentsTask"] {
            tasks.extend(self.get_task(key).await?);
        }
        Ok(tasks)
    }
    async fn get_task(&self, task_id: &str) -> Result<Option<TaskInfo>, ServiceError> {
        Ok(Some(TaskInfo {
            name: Some(task_id.to_owned()),
            state: if self.running {
                TaskState::Running
            } else {
                TaskState::Idle
            },
            current_progress_percentage: None,
            id: Some(task_id.to_owned()),
            last_execution_result: None,
            triggers: Vec::new(),
            description: None,
            category: None,
            is_hidden: false,
            key: Some(task_id.to_owned()),
        }))
    }
    async fn start_task(&self, task_id: &str) -> Result<(), ServiceError> {
        self.started.lock().unwrap().push(task_id.to_owned());
        Ok(())
    }
    async fn cancel_task(&self, _task_id: &str) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn update_triggers(
        &self,
        _task_id: &str,
        _triggers: &[ferrofin_model::tasks::TaskTriggerInfo],
    ) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// A config manager backing only the branding get/set the CSS routes use.
#[derive(Default)]
struct MemConfig {
    branding: Mutex<BrandingOptions>,
}

#[async_trait]
impl ServerConfigurationManager for MemConfig {
    fn application_paths(&self) -> Arc<dyn ServerApplicationPaths> {
        Arc::new(FakePaths)
    }
    async fn configuration(&self) -> Result<Arc<ServerConfiguration>, ServiceError> {
        Ok(Arc::new(ServerConfiguration::default()))
    }
    async fn update_configuration(
        &self,
        _configuration: &ServerConfiguration,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_branding(&self) -> Result<BrandingOptions, ServiceError> {
        Ok(self.branding.lock().unwrap().clone())
    }
    async fn update_branding(&self, branding: &BrandingOptions) -> Result<(), ServiceError> {
        *self.branding.lock().unwrap() = branding.clone();
        Ok(())
    }
}

/// A plugin manager that knows the Intro Skipper extension (version + config).
struct MemPlugins;

#[async_trait]
impl PluginManager for MemPlugins {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok((id == INTRO_SKIPPER_ID).then(|| PluginDescriptor {
            id,
            name: "Intro Skipper".to_owned(),
            version: "1.2.3".to_owned(),
            description: String::new(),
            enabled: true,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: None,
            not_supported: false,
        }))
    }
    async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
        Ok(br#"{"SkipbuttonHideDelay":11}"#.to_vec())
    }
    async fn set_plugin_configuration(
        &self,
        _id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn plugin_image(&self, _id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// Builds an authenticated `AppState` with the four working fakes wired in.
fn build_app(segments: Arc<MemSegments>, tasks: Arc<MemTasks>, config: Arc<MemConfig>) -> AppState {
    // Every route but the two episode reads is `RequiresElevation` upstream.
    build_app_as(
        segments,
        tasks,
        config,
        Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
    )
}

/// [`build_app`] with the authentication seam chosen by the caller, so the
/// elevation-gated route can be driven as a plain user *and* as an API key.
fn build_app_as(
    segments: Arc<MemSegments>,
    tasks: Arc<MemTasks>,
    config: Arc<MemConfig>,
    auth: Arc<dyn ferrofin_traits::net::AuthService>,
) -> AppState {
    build_app_over(Arc::new(FakeLibrary), segments, tasks, config, auth)
}

/// [`build_app_as`] over the library the caller gives.
fn build_app_over(
    library: Arc<dyn ferrofin_traits::library::LibraryManager>,
    segments: Arc<MemSegments>,
    tasks: Arc<MemTasks>,
    config: Arc<MemConfig>,
    auth: Arc<dyn ferrofin_traits::net::AuthService>,
) -> AppState {
    AppState::new(
        library,
        Arc::new(FakeUsers),
        Arc::new(FakeUserViews),
        Arc::new(FakeUserData),
        Arc::new(FakeMediaSources),
        Arc::new(FakeSessions),
        Arc::new(FakeSystem),
        Arc::new(FakeAppHost),
        config,
        Arc::new(FakeProviders),
        Arc::new(FakeMusic),
        Arc::new(FakeSimilarItems),
        Arc::new(FakeSearch),
        Arc::new(FakeDto),
        Arc::new(FakeAuthContext),
        auth,
        Arc::new(ferrofin_api::test_support::FakeQuickConnect),
        Arc::new(FakePlaylists),
        Arc::new(FakeCollections),
        Arc::new(FakeTvSeries),
        Arc::new(FakeSubtitles),
        Arc::new(FakeLyrics),
        segments,
        Arc::new(FakeTrickplay),
        Arc::new(FakeDevices),
        Arc::new(FakeClientEventLogger),
        Arc::new(FakeApiKeys),
        Arc::new(FakeLocalization),
        Arc::new(FakeDisplayPreferences),
        Arc::new(FakeActivity),
        Arc::new(FakeFileSystem),
        tasks,
    )
    .with_plugins(Arc::new(MemPlugins))
}

async fn send(app: AppState, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Emby-Token", "tok")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let resp = create_router(app).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn state() -> (Arc<MemSegments>, AppState) {
    let seg = Arc::new(MemSegments::default());
    let app = build_app(
        seg.clone(),
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        }),
        Arc::new(MemConfig::default()),
    );
    (seg, app)
}

/// One recorded cache erase: the items (all when `None`) and the mode.
type CacheErase = (Option<Vec<Uuid>>, Option<Mode>);

/// An analysis runtime that records what the routes ask of it.
#[derive(Default)]
struct FakeAnalysis {
    running: std::sync::atomic::AtomicBool,
    rescans: Mutex<Vec<Uuid>>,
    erased: Mutex<Vec<CacheErase>>,
    /// The server's facts each support bundle was built with.
    bundles: Mutex<Vec<ferrofin_traits::intro_skipper::SupportBundleHost>>,
    resets: std::sync::atomic::AtomicUsize,
    /// Each excluded clear's `eraseTombstones`.
    cleared: Mutex<Vec<bool>>,
    /// `UpdateMediaSegments` turned off.
    publish_off: std::sync::atomic::AtomicBool,
    /// What the dashboard shows under each known season key.
    displayed: Mutex<HashMap<Uuid, DisplayedSeason>>,
}

impl FakeAnalysis {
    /// One that shows `season` of `series` with its `episodes` (all
    /// analysed), and `movie` as its own season.
    fn of_season(series: Uuid, season: Uuid, episodes: [Uuid; 2], movie: Uuid) -> Self {
        let analysis = Self::default();
        analysis.displayed.lock().unwrap().extend([
            (
                season,
                DisplayedSeason {
                    series_id: series,
                    shown: episodes.iter().map(|&id| (id, "item".to_owned())).collect(),
                    episodes: episodes.to_vec(),
                },
            ),
            (
                movie,
                DisplayedSeason {
                    series_id: movie,
                    shown: vec![(movie, "item".to_owned())],
                    episodes: vec![movie],
                },
            ),
        ]);
        analysis
    }
}

#[async_trait]
impl ferrofin_traits::intro_skipper::IntroSkipperAnalysis for FakeAnalysis {
    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn scan_status(&self, season_id: Uuid) -> ferrofin_traits::intro_skipper::ScanStatus {
        ferrofin_traits::intro_skipper::ScanStatus {
            is_running: self.is_running(),
            is_queued: self.rescans.lock().unwrap().contains(&season_id),
            failed: false,
        }
    }
    async fn rescan(&self, season_id: Uuid) -> Result<(), ServiceError> {
        self.running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.rescans.lock().unwrap().push(season_id);
        Ok(())
    }
    async fn erase_cache(
        &self,
        items: Option<&[Uuid]>,
        mode: Option<Mode>,
    ) -> Result<u64, ServiceError> {
        self.erased
            .lock()
            .unwrap()
            .push((items.map(<[Uuid]>::to_vec), mode));
        Ok(0)
    }
    async fn clear_excluded(
        &self,
        erase_tombstones: bool,
    ) -> Result<ferrofin_traits::intro_skipper::ExcludedClear, ServiceError> {
        self.cleared.lock().unwrap().push(erase_tombstones);
        Ok(ferrofin_traits::intro_skipper::ExcludedClear {
            affected_items: 2,
            removed_segments: 3,
            removed_cache_entries: 4,
        })
    }
    // The routes never drive automatic analysis.
    async fn items_changed(&self, _added: &[Uuid], _updated: &[Uuid], _removed: &[Uuid]) {}
    async fn plugin_configuration_changed(&self, _plugin_id: Uuid) {}
    async fn support_bundle(
        &self,
        host: ferrofin_traits::intro_skipper::SupportBundleHost,
    ) -> ferrofin_model::intro_skipper::SupportBundle {
        self.bundles.lock().unwrap().push(host);
        ferrofin_model::intro_skipper::SupportBundle::new(vec![
            ferrofin_model::intro_skipper::SupportBundleSection::entries(
                "Overview",
                vec![ferrofin_model::intro_skipper::SupportBundleEntry::new(
                    "FFmpeg", "okay",
                )],
            ),
        ])
    }
    async fn reset_configuration(&self) -> Result<(), ServiceError> {
        self.resets
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    /// The extension's typed settings, as its parse of the plugin config
    /// above (`SkipbuttonHideDelay` 11) gives them.
    async fn settings(&self) -> ferrofin_traits::intro_skipper::IntroSkipperSettings {
        ferrofin_traits::intro_skipper::IntroSkipperSettings {
            skip_button_hide_delay: 11,
            update_media_segments: !self.publish_off.load(std::sync::atomic::Ordering::SeqCst),
        }
    }
    async fn hides_intros(&self, _item_id: Uuid) -> bool {
        false
    }
    async fn displayed_season(&self, key: Uuid) -> Result<Option<DisplayedSeason>, ServiceError> {
        Ok(self.displayed.lock().unwrap().get(&key).cloned())
    }
}

/// `ExcludedTimestamps/Clear` answers the dashboard's PascalCase counts.
#[tokio::test]
async fn clear_excluded_reports_its_counts() {
    let analysis = Arc::new(FakeAnalysis::default());
    let (status, body) = send(
        with_analysis(&analysis),
        "POST",
        "/Intros/ExcludedTimestamps/Clear",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"AffectedItems":2,"RemovedSegments":3,"RemovedCacheEntries":4}"#
    );
    // `bool eraseTombstones = true`.
    let (status, _) = send(
        with_analysis(&analysis),
        "POST",
        "/Intros/ExcludedTimestamps/Clear?eraseTombstones=False",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(*analysis.cleared.lock().unwrap(), [true, false]);
    // Detached (no extension): a 500.
    let (status, _) = send(state().1, "POST", "/Intros/ExcludedTimestamps/Clear", "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

fn with_analysis(analysis: &Arc<FakeAnalysis>) -> AppState {
    let (_seg, app) = state();
    app.with_intro_skipper_analysis(Arc::clone(analysis) as _)
}

/// `ScanSeason` queues a manual scan (PR 983): 202, again while one runs
/// (no 409), and 404 unless the id is a season of the series in the route or
/// a movie under its own id (PR 978). Both status routes report it: 10.11's
/// `ScanStatus` and 12.0's `ScanStatus/{SeasonId}`.
#[tokio::test]
async fn scan_season_queues_a_scan_and_both_status_routes_report_it() {
    let (app, _seg, series, season, episodes, movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, episodes, movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    let (status, body) = send(app.clone(), "GET", "/Intros/ScanStatus", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"isRunning":false}"#);
    let season_status = format!("/Intros/ScanStatus/{season}");
    let (status, body) = send(app.clone(), "GET", &season_status, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"isRunning":false,"isQueued":false,"failed":false}"#
    );

    let uri = format!("/Intros/ScanSeason/{series}/{season}");
    for _ in 0..2 {
        let (status, _) = send(app.clone(), "POST", &uri, "").await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let (status, _) = send(
        app.clone(),
        "POST",
        &format!("/Intros/ScanSeason/{movie}/{movie}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        analysis.rescans.lock().unwrap().as_slice(),
        [season, season, movie]
    );

    let (_, body) = send(app.clone(), "GET", "/Intros/ScanStatus", "").await;
    assert_eq!(body, r#"{"isRunning":true}"#);
    let (_, body) = send(app.clone(), "GET", &season_status, "").await;
    assert_eq!(body, r#"{"isRunning":true,"isQueued":true,"failed":false}"#);

    // Not a season of that series, a movie under another id, unknown ids.
    for uri in [
        format!("/Intros/ScanSeason/{movie}/{season}"),
        format!("/Intros/ScanSeason/{series}/{movie}"),
        format!("/Intros/ScanSeason/{series}/{}", Uuid::new_v4()),
    ] {
        let (status, _) = send(app.clone(), "POST", &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(analysis.rescans.lock().unwrap().len(), 3);
}

/// [`with_season`]'s app, whose analysis shows `a` and `b` under the season
/// but analyses `a` only (`b` virtual, unprobed or excluded), and knows an
/// `empty` season of the series. Each episode holds a Credits segment.
/// `(app, series, season, empty, movie, [a, b])`.
async fn shown_season() -> (AppState, Uuid, Uuid, Uuid, Uuid, [Uuid; 2]) {
    let (app, _seg, series, season, [a, b], movie) = with_season();
    let empty = Uuid::from_u128(0x75);
    let analysis = FakeAnalysis::of_season(series, season, [a, b], movie);
    {
        let mut displayed = analysis.displayed.lock().unwrap();
        displayed.get_mut(&season).unwrap().episodes = vec![a];
        displayed.insert(
            empty,
            DisplayedSeason {
                series_id: series,
                ..DisplayedSeason::default()
            },
        );
    }
    let app = app.with_intro_skipper_analysis(Arc::new(analysis));
    for item in [a, b] {
        app.intro_skipper
            .update_timestamp(stored(item, Mode::Credits, 900.0, 960.0))
            .await
            .unwrap();
    }
    (app, series, season, empty, movie, [a, b])
}

/// 12.0's `GetSeasonEpisodes` (PR 978) lists the season the dashboard shows
/// (`ResolveDisplayed`), 404 unless the id is a season of the series in the
/// route or a movie under its own id; a known season with nothing to show
/// is an empty list. `EraseSeasonAsync` has the same 404s, and
/// `AnalyzerActions` knows the same keys (`IsKnownKey`).
#[tokio::test]
async fn show_lists_the_season_the_dashboard_shows() {
    let (app, series, season, empty, movie, [a, b]) = shown_season().await;
    let get = |uri: String| {
        let app = app.clone();
        async move { send(app, "GET", &uri, "").await }
    };
    let listed = |ids: &[Uuid]| {
        let items: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"Id":"{}","Name":"item"}}"#, id.simple()))
            .collect();
        (StatusCode::OK, format!("[{}]", items.join(",")))
    };
    assert_eq!(
        get(format!("/Intros/Show/{series}/{season}")).await,
        listed(&[a, b])
    );
    assert_eq!(
        get(format!("/Intros/Show/{series}/{empty}")).await,
        listed(&[])
    );
    assert_eq!(
        get(format!("/Intros/Show/{movie}/{movie}")).await,
        listed(&[movie])
    );
    for (method, uri) in [
        ("GET", format!("/Intros/Show/{movie}/{season}")),
        ("GET", format!("/Intros/Show/{series}/{movie}")),
        ("GET", format!("/Intros/Show/{series}/{a}")),
        ("GET", format!("/Intros/Show/{series}/{}", Uuid::new_v4())),
        (
            "DELETE",
            format!("/Intros/Show/{}/{season}", Uuid::new_v4()),
        ),
        (
            "DELETE",
            format!("/Intros/Show/{series}/{}", Uuid::new_v4()),
        ),
        ("GET", format!("/Intros/AnalyzerActions/{}", Uuid::new_v4())),
    ] {
        let (status, _) = send(app.clone(), method, &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    for key in [season, empty, movie] {
        let (status, _) = get(format!("/Intros/AnalyzerActions/{key}")).await;
        assert_eq!(status, StatusCode::OK, "{key}");
    }
}

/// 12.0's `EraseSeasonAsync` (PR 978) erases the episodes the analysis takes
/// among those shown, and a known season with nothing to erase is a no-op;
/// `DisabledItems` filters the episodes shown.
#[tokio::test]
async fn show_erases_only_what_the_analysis_takes() {
    let (app, series, season, empty, _movie, [a, b]) = shown_season().await;
    for key in [empty, season] {
        let uri = format!("/Intros/Show/{series}/{key}");
        let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
    }
    assert_eq!(app.intro_skipper.segments(a).await.unwrap(), []);
    assert_eq!(
        app.intro_skipper.segments(b).await.unwrap().len(),
        1,
        "not analysed, kept"
    );
    app.intro_skipper
        .set_excluded(season, b, true)
        .await
        .unwrap();
    let get = |uri: String| {
        let app = app.clone();
        async move { send(app, "GET", &uri, "").await.1 }
    };
    assert_eq!(
        get(format!("/Intros/DisabledItems/{season}")).await,
        format!(r#"["{}"]"#, b.simple())
    );
    assert_eq!(get(format!("/Intros/DisabledItems/{empty}")).await, "[]");
}

/// `GET`/`POST /Intros/AnalysisOverrides` (PR 994, PR 995, PR 1180): 404
/// unless the id is a season key (`IsKnownKey`: a season of a known series,
/// or a movie), 400
/// for a percentage outside 1–50 or a length limit under 1; a saved season
/// reads its overrides back, null members left out, and no other season's
/// change; a save without a preview choice keeps the stored one; before the
/// preview-setting migration a season without a choice reads the plugin-wide
/// switch's (the detached analysis: off).
#[tokio::test]
async fn analysis_overrides_are_saved_per_season() {
    let (app, _seg, _series, season, _, movie) = with_season();
    let read = async |id: Uuid| {
        send(
            app.clone(),
            "GET",
            &format!("/Intros/AnalysisOverrides/{id}"),
            "",
        )
        .await
    };
    let save = async |body: String| {
        send(
            app.clone(),
            "POST",
            "/Intros/AnalysisOverrides/UpdateSeason",
            &body,
        )
        .await
    };
    assert_eq!(
        read(season).await,
        (
            StatusCode::OK,
            r#"{"PreviewFromCreditsEnd":false,"PreviewFromCreditsEndRecommended":false}"#
                .to_owned()
        )
    );
    let (status, _) = save(format!(
        r#"{{"id":"{season}","analysisPercent":40,"analysisLengthLimit":8,"previewFromCreditsEnd":true,"subtitleRecapDetection":false,"subtitlePreviewDetection":null}}"#
    ))
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        read(season).await.1,
        r#"{"AnalysisPercent":40,"AnalysisLengthLimit":8,"PreviewFromCreditsEnd":true,"PreviewFromCreditsEndRecommended":false,"SubtitleRecapDetection":false}"#
    );
    assert_eq!(
        read(movie).await.1,
        r#"{"PreviewFromCreditsEnd":false,"PreviewFromCreditsEndRecommended":false}"#,
        "another season's change"
    );
    // The earlier nullable contract: no preview choice keeps the stored one.
    let (status, _) = save(format!(r#"{{"Id":"{movie}","AnalysisPercent":1}}"#)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = save(format!(r#"{{"Id":"{season}","AnalysisLengthLimit":1}}"#)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        read(season).await.1,
        r#"{"AnalysisLengthLimit":1,"PreviewFromCreditsEnd":true,"PreviewFromCreditsEndRecommended":false}"#
    );
    // An empty string is a nullable member's null
    // (`JsonNullableStructConverter`): the limit goes, the preview choice stays.
    for member in [
        "AnalysisPercent",
        "AnalysisLengthLimit",
        "PreviewFromCreditsEnd",
        "SubtitleRecapDetection",
        "SubtitlePreviewDetection",
    ] {
        let (status, body) = save(format!(r#"{{"Id":"{season}","{member}":""}}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{member}: {body}");
    }
    assert_eq!(
        read(season).await.1,
        r#"{"PreviewFromCreditsEnd":true,"PreviewFromCreditsEndRecommended":false}"#
    );
    for body in [
        format!(r#"{{"Id":"{season}","AnalysisPercent":0}}"#),
        format!(r#"{{"Id":"{season}","AnalysisPercent":51}}"#),
        format!(r#"{{"Id":"{season}","AnalysisLengthLimit":0}}"#),
    ] {
        assert_eq!(
            save(body.clone()).await,
            (
                StatusCode::BAD_REQUEST,
                r#""Analysis overrides are outside the supported range.""#.to_owned()
            ),
            "{body}"
        );
    }
    let unknown = Uuid::new_v4();
    let (status, problem) = read(unknown).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(problem.contains(r#""title":"Not Found""#), "{problem}");
    for body in [
        format!(r#"{{"Id":"{unknown}","AnalysisPercent":0}}"#),
        r#"{"AnalysisPercent":10}"#.to_owned(),
    ] {
        let (status, _) = save(body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
}

/// `eraseCache` erases the mode's cached fingerprints — only for
/// Introduction and Credits, as upstream.
#[tokio::test]
async fn erase_timestamps_erases_the_cache_when_asked() {
    let analysis = Arc::new(FakeAnalysis::default());
    for query in [
        "mode=Credits&eraseCache=true",
        "mode=Recap&eraseCache=true",
        "mode=Introduction",
    ] {
        let (status, _) = send(
            with_analysis(&analysis),
            "POST",
            &format!("/Intros/EraseTimestamps?{query}"),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{query}");
    }
    assert_eq!(
        analysis.erased.lock().unwrap().as_slice(),
        [(None, Some(Mode::Credits))]
    );
}

#[tokio::test]
async fn erase_timestamps_deletes_matching_provider_rows() {
    let (seg, app) = state();
    let item = Uuid::new_v4();
    // Two IntroSkipper rows (Intro + Outro) and one other-provider row.
    seg.rows.lock().unwrap().push((
        ferrofin_traits::intro_skipper::provider_id(),
        MediaSegmentDto {
            id: Uuid::new_v4(),
            item_id: item,
            type_: MediaSegmentType::Intro,
            start_ticks: 0,
            end_ticks: 1,
        },
    ));
    seg.rows.lock().unwrap().push((
        ferrofin_traits::intro_skipper::provider_id(),
        MediaSegmentDto {
            id: Uuid::new_v4(),
            item_id: item,
            type_: MediaSegmentType::Outro,
            start_ticks: 0,
            end_ticks: 1,
        },
    ));
    seg.rows.lock().unwrap().push((
        "Other".to_owned(),
        MediaSegmentDto {
            id: Uuid::new_v4(),
            item_id: item,
            type_: MediaSegmentType::Intro,
            start_ticks: 0,
            end_ticks: 1,
        },
    ));

    let other = Uuid::from_u128(0x54);
    app.intro_skipper
        .update_timestamp(stored(other, Mode::Introduction, 0.0, 30.0))
        .await
        .unwrap();
    app.intro_skipper
        .update_timestamp(stored(other, Mode::Credits, 900.0, 960.0))
        .await
        .unwrap();
    // `[FromQuery] AnalysisMode mode` is non-nullable: absent is Introduction.
    let (status, _) = send(app.clone(), "POST", "/Intros/EraseTimestamps", "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let left = app.intro_skipper.segments(other).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].mode, Mode::Credits);
    let (status, _) = send(app.clone(), "POST", "/Intros/EraseTimestamps?mode=99", "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(app, "POST", "/Intros/EraseTimestamps?mode=Introduction", "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows = seg.rows.lock().unwrap();
    // The IntroSkipper Intro row is gone; the Outro and the other provider stay.
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(
        |(p, s)| !(*p == ferrofin_traits::intro_skipper::provider_id()
            && s.type_ == MediaSegmentType::Intro)
    ));
}

#[tokio::test]
async fn erase_timestamps_rejects_bad_mode() {
    let (_seg, app) = state();
    let (status, _) = send(app, "POST", "/Intros/EraseTimestamps?mode=bogus", "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn plugin_metadata_and_support_bundle() {
    let (_seg, app) = state();
    let (status, body) = send(app.clone(), "GET", "/IntroSkipper", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"version":"1.2.3"}"#);

    let (status, body) = send(app.clone(), "GET", "/MediaSegmentsApi", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"version":"1.2.3"}"#);

    // Detached (no extension): the server's facts alone.
    let (status, body) = send(app, "GET", "/IntroSkipper/SupportBundle", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            // The fake server reports no version.
            "**Overview**\n\n* Jellyfin version: `unknown (Ferrofin {})`\n* Plugin version: `1.2.3`\n* Analysis: `not attached`\n",
            ferrofin_health::RELEASE_VERSION
        )
    );
}

/// `GetSupportBundleJson` answers the sections and their Markdown, and
/// `GetSupportBundle` the same Markdown; both hand the analysis the server's
/// facts: the versions and the detection task (`DetectSegmentsTask`).
#[tokio::test]
async fn the_support_bundle_routes_answer_json_and_markdown() {
    let analysis = Arc::new(FakeAnalysis::default());
    let app = with_analysis(&analysis);
    let (status, body) = send(app.clone(), "GET", "/IntroSkipper/SupportBundle/Json", "").await;
    assert_eq!(status, StatusCode::OK);
    let markdown = "**Overview**\n\n* FFmpeg: `okay`\n";
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({
            "Sections": [{"Title": "Overview", "Collapsed": false, "Entries": [{"Label": "FFmpeg", "Value": "okay"}]}],
            "Markdown": markdown,
        })
    );
    let (status, body) = send(app, "GET", "/IntroSkipper/SupportBundle", "").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, markdown));

    let hosts = analysis.bundles.lock().unwrap();
    assert_eq!(hosts.len(), 2);
    let host = &hosts[0];
    assert_eq!(
        host.jellyfin_version,
        format!("unknown (Ferrofin {})", ferrofin_health::RELEASE_VERSION)
    );
    assert_eq!(host.plugin_version, "1.2.3");
    assert_eq!(host.ffmpeg_path, None);
    assert_eq!(
        host.detect_task
            .as_ref()
            .and_then(|task| task.key.as_deref()),
        Some("IntroSkipperDetectSegmentsTask")
    );
}

/// `ResetConfiguration` answers 204 once the analysis has reset the
/// settings; without the extension it is a server error.
#[tokio::test]
async fn the_configuration_reset_answers_no_content() {
    let analysis = Arc::new(FakeAnalysis::default());
    let (status, body) = send(
        with_analysis(&analysis),
        "POST",
        "/IntroSkipper/Configuration/Reset",
        "",
    )
    .await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    assert_eq!(analysis.resets.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (status, _) = send(state().1, "POST", "/IntroSkipper/Configuration/Reset", "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

/// `RecheckAnalysis_StoresANewRequest` (PR 1197): 204, and the store holds
/// a new re-check request; the route queues no pass.
#[tokio::test]
async fn the_analysis_recheck_stores_a_new_request() {
    let analysis = Arc::new(FakeAnalysis::default());
    let app = with_analysis(&analysis);
    let before = app.intro_skipper.analysis_recheck_request().await.unwrap();
    let (status, body) = send(app.clone(), "POST", "/Intros/RecheckAnalysis", "").await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    let after = app.intro_skipper.analysis_recheck_request().await.unwrap();
    assert_ne!(after, before);
    assert!(
        analysis.rescans.lock().unwrap().is_empty(),
        "no pass queued"
    );
}

#[tokio::test]
async fn no_op_success_routes() {
    let (_seg, app) = state();
    for (method, uri, body) in [("POST", "/Intros/RebuildDatabase", "")] {
        let (status, _) = send(app.clone(), method, uri, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{method} {uri}");
    }
}

fn stored(
    item: Uuid,
    mode: Mode,
    start: f64,
    end: f64,
) -> ferrofin_traits::intro_skipper::StoredSegment {
    ferrofin_traits::intro_skipper::StoredSegment {
        item_id: item,
        mode,
        start,
        end,
        is_user_provided: false,
        source: ferrofin_model::intro_skipper::SegmentSource::Unknown,
        config_hash: String::new(),
    }
}

/// `GET Episode/{id}/IntroSkipperSegments` reads the plugin's tier
/// (`GetTimestampsAsync`: the earliest per mode) and keys the dictionary by the
/// `AnalysisMode` names, as STJ writes enum dictionary keys.
#[tokio::test]
async fn skippable_segments_come_from_the_tier_keyed_by_mode_name() {
    let (_seg, app) = state();
    let item = Uuid::from_u128(0x51);
    for segment in [
        stored(item, Mode::Introduction, 40.0, 70.0),
        stored(item, Mode::Commercial, 600.0, 630.0),
        stored(item, Mode::Commercial, 300.0, 330.0),
    ] {
        app.intro_skipper.update_timestamp(segment).await.unwrap();
    }
    let (status, body) = send(
        app,
        "GET",
        &format!("/Episode/{item}/IntroSkipperSegments"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["Introduction"]["Start"], 40.0);
    assert_eq!(json["Commercial"]["Start"], 300.0, "the earliest of a mode");
    assert_eq!(json.as_object().unwrap().len(), 2);
}

/// `GET Intros/DisabledEpisodes/{SeasonId}` lists the season's excluded
/// episodes as `"N"`-form GUIDs (an unknown season has none).
#[tokio::test]
async fn disabled_episodes_list_the_seasons_exclusions() {
    let (_seg, app) = state();
    let (season, a, b) = (
        Uuid::from_u128(0x60),
        Uuid::from_u128(0x61),
        Uuid::from_u128(0x62),
    );
    app.intro_skipper
        .set_excluded(season, b, true)
        .await
        .unwrap();
    app.intro_skipper
        .set_excluded(season, a, true)
        .await
        .unwrap();
    app.intro_skipper
        .set_excluded(Uuid::from_u128(0x63), a, true)
        .await
        .unwrap();
    let (status, body) = send(
        app.clone(),
        "GET",
        &format!("/Intros/DisabledEpisodes/{season}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, format!(r#"["{}","{}"]"#, a.simple(), b.simple()));
    let (_, body) = send(
        app,
        "GET",
        &format!("/Intros/DisabledEpisodes/{}", Uuid::from_u128(0x64)),
        "",
    )
    .await;
    assert_eq!(body, "[]");
}

/// A library holding a season with two episodes, and a movie:
/// `(state, published rows, series, season, [a, b], movie)`.
fn with_season() -> (AppState, Arc<MemSegments>, Uuid, Uuid, [Uuid; 2], Uuid) {
    with_episodes([Uuid::from_u128(0x72), Uuid::from_u128(0x73)])
}

/// [`with_season`] with the given episodes.
fn with_episodes(episodes: [Uuid; 2]) -> (AppState, Arc<MemSegments>, Uuid, Uuid, [Uuid; 2], Uuid) {
    use ferrofin_model::data::BaseItemKind;
    let seg = Arc::new(MemSegments::default());
    let (series, season, movie) = (
        Uuid::from_u128(0x70),
        Uuid::from_u128(0x71),
        Uuid::from_u128(0x74),
    );
    let item = |id: Uuid, kind: BaseItemKind| {
        ferrofin_api::test_support::minimal_base_item(
            id,
            "item",
            kind.stored_type_name().expect("stored name"),
        )
    };
    let mut items: Vec<_> = episodes
        .iter()
        .map(|&id| {
            let mut episode = item(id, BaseItemKind::Episode);
            episode.season_id = Some(season.to_string());
            episode
        })
        .collect();
    let mut season_item = item(season, BaseItemKind::Season);
    season_item.series_id = Some(series.to_string());
    items.push(season_item);
    items.push(item(series, BaseItemKind::Series));
    items.push(item(movie, BaseItemKind::Movie));
    let app = build_app_over(
        Arc::new(ferrofin_api::test_support::ItemsLibrary(items)),
        seg.clone(),
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        }),
        Arc::new(MemConfig::default()),
        Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
    )
    .with_intro_skipper_analysis(Arc::new(FakeAnalysis::of_season(
        series, season, episodes, movie,
    )));
    (app, seg, series, season, episodes, movie)
}

/// `UpdateSegmentRequest.Type` is an `AnalysisMode?`: an empty string is its
/// null (`JsonNullableStructConverter`) and keeps the segment's mode, as an
/// omitted one does; an unknown name is a 400.
#[tokio::test]
async fn a_blank_type_keeps_the_updated_segments_mode() {
    let (app, _seg, _, _, [episode, _], _) = with_season();
    app.intro_skipper
        .update_timestamp(analysed(episode, Mode::Recap, 10.0, 60.0))
        .await
        .unwrap();
    let list = format!("/Episode/{episode}/Segments");
    let (_, body) = send(app.clone(), "GET", &list, "").await;
    let stored = json(&body)[0].clone();
    let segment = format!("{list}/{}", stored["Id"].as_str().unwrap());
    let (status, body) = send(
        app.clone(),
        "PUT",
        &segment,
        r#"{"Start":12,"End":61,"Type":""}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json(&body)["Type"], stored["Type"], "{body}");
    assert_eq!(json(&body)["Start"], 12.0, "{body}");
    let (status, _) = send(app, "PUT", &segment, r#"{"Start":12,"End":61,"Type":"x"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// The segment routes reopen and re-arm the item's own record, wherever its
/// season: a change to an in-season special, stored under its Specials
/// season, touches only its record, as 12.0 keys records by item.
#[tokio::test]
async fn a_hosted_specials_change_reopens_its_own_record() {
    use ferrofin_model::data::BaseItemKind;
    let (series, host, specials, special, sibling) = (
        Uuid::from_u128(0x80),
        Uuid::from_u128(0x81),
        Uuid::from_u128(0x82),
        Uuid::from_u128(0x83),
        Uuid::from_u128(0x84),
    );
    let episode = |id: Uuid, season: Uuid| {
        let mut row = ferrofin_api::test_support::minimal_base_item(
            id,
            "item",
            BaseItemKind::Episode
                .stored_type_name()
                .expect("stored name"),
        );
        row.season_id = Some(season.to_string());
        row
    };
    let seg = Arc::new(MemSegments::default());
    let app = build_app_over(
        Arc::new(ferrofin_api::test_support::ItemsLibrary(vec![
            episode(special, specials),
            episode(sibling, host),
        ])),
        seg.clone(),
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        }),
        Arc::new(MemConfig::default()),
        Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
    )
    .with_intro_skipper_analysis(Arc::new(FakeAnalysis::of_season(
        series,
        host,
        [special, sibling],
        Uuid::from_u128(0x85),
    )));
    app.intro_skipper
        .update_timestamp(analysed(special, Mode::Introduction, 10.0, 60.0))
        .await
        .unwrap();
    app.intro_skipper
        .mark_analyzed(
            Mode::Introduction,
            &unversioned(&[special, sibling]),
            "h",
            "K",
        )
        .await
        .unwrap();
    let both = [special, sibling];
    let listed = || recorded(app.intro_skipper.as_ref(), Mode::Introduction, &both);
    let (status, body) = send(
        app.clone(),
        "GET",
        &format!("/Episode/{special}/Segments"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let intro = json(&body)[0]["Id"].as_str().unwrap().to_owned();
    let segment = format!("/Episode/{special}/Segments/{intro}");
    let (status, _) = send(app.clone(), "DELETE", &segment, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(listed().await, std::collections::HashSet::from([sibling]));
    let (status, _) = send(app.clone(), "POST", &format!("{segment}/Restore"), "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed().await,
        std::collections::HashSet::from([special, sibling])
    );
}

/// Which of `ids` have a record of `mode` (`AnalyzedItems`).
async fn recorded(
    store: &dyn ferrofin_traits::intro_skipper::IntroSkipperStore,
    mode: Mode,
    ids: &[Uuid],
) -> std::collections::HashSet<Uuid> {
    (store.analysis_records(ids).await.unwrap().into_keys())
        .filter(|(_, of)| *of == mode)
        .map(|(id, _)| id)
        .collect()
}

/// `ids` recorded without a file version.
fn unversioned(ids: &[Uuid]) -> Vec<(Uuid, Option<i64>)> {
    ids.iter().map(|id| (*id, None)).collect()
}

/// The plugin's published rows of `item`, as `(type, start ticks)`.
fn published(seg: &MemSegments, item: Uuid) -> Vec<(MediaSegmentType, i64)> {
    let mut rows: Vec<_> = seg
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, s)| *p == ferrofin_traits::intro_skipper::provider_id() && s.item_id == item)
        .map(|(_, s)| (s.type_, s.start_ticks))
        .collect();
    rows.sort_by_key(|row| row.1);
    rows
}

/// B17 (12.0's store `1390a29`, PR 1091): a user's segment is still served
/// while its episode is disabled, and survives a mode erase and a season
/// erase; the erased mode is analysed again.
#[tokio::test]
async fn user_segments_survive_disabling_and_erases() {
    let (app, seg, series, season, [a, b], _) = with_season();
    let user = ferrofin_traits::intro_skipper::StoredSegment {
        is_user_provided: true,
        source: ferrofin_model::intro_skipper::SegmentSource::User,
        ..stored(a, Mode::Introduction, 0.0, 30.0)
    };
    for segment in [
        user.clone(),
        stored(a, Mode::Credits, 900.0, 960.0),
        stored(b, Mode::Introduction, 10.0, 40.0),
    ] {
        app.intro_skipper.update_timestamp(segment).await.unwrap();
    }
    app.intro_skipper
        .mark_analyzed(Mode::Introduction, &unversioned(&[a, b]), "h", "K")
        .await
        .unwrap();

    let (status, _) = send(
        app.clone(),
        "PUT",
        &format!("/Intros/DisabledItems/{a}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        published(&seg, a),
        [(MediaSegmentType::Intro, 0)],
        "only the user's segment is served while disabled"
    );

    let (status, _) = send(
        app.clone(),
        "POST",
        "/Intros/EraseTimestamps?mode=Introduction",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let left = app.intro_skipper.segments(b).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    let rows = published(&seg, b);
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(
        published(&seg, a),
        [(MediaSegmentType::Intro, 0)],
        "the kept segment is published again"
    );
    assert!(
        recorded(app.intro_skipper.as_ref(), Mode::Introduction, &[a, b])
            .await
            .is_empty(),
        "the erased mode is analysed again"
    );

    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/Intros/Show/{series}/{season}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(app.intro_skipper.segments(a).await.unwrap(), [user]);

    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/Intros/DisabledItems/{a}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(published(&seg, a), [(MediaSegmentType::Intro, 0)]);
    let (_, body) = send(
        app.clone(),
        "GET",
        &format!("/Episode/{a}/IntroSkipperSegments"),
        "",
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["Introduction"]["End"], 30.0, "{body}");
}

/// B17 (12.0's tombstones, `1390a29`): the editor's delete of an analysed
/// segment keeps a tombstone, so analysis does not store that range again,
/// and drops the episode's record of the mode; an erase with
/// `eraseTombstones=false` keeps it refusing, the default erase lets the
/// range be found again.
#[tokio::test]
async fn a_deleted_analysed_segment_stays_deleted_until_an_erase() {
    let (app, seg, series, season, [a, b], _) = with_season();
    app.intro_skipper
        .update_timestamp(stored(a, Mode::Introduction, 0.0, 30.0))
        .await
        .unwrap();
    app.intro_skipper
        .mark_analyzed(Mode::Introduction, &unversioned(&[a, b]), "h", "K")
        .await
        .unwrap();
    ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), a)
        .await
        .unwrap();
    let id = seg.rows.lock().unwrap()[0].1.id;
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/MediaSegmentsApi/{id}?itemId={a}&type=Intro"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = published(&seg, a);
    assert!(rows.is_empty(), "{rows:?}");
    let left = app.intro_skipper.segments(a).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(
        recorded(app.intro_skipper.as_ref(), Mode::Introduction, &[a, b]).await,
        std::collections::HashSet::from([b])
    );

    // Analysis finds it again, a second later.
    let again = stored(a, Mode::Introduction, 1.0, 31.0);
    assert!(
        !app.intro_skipper
            .update_timestamp(again.clone())
            .await
            .unwrap()
    );
    for (method, uri) in [
        (
            "POST",
            "/Intros/EraseTimestamps?mode=Introduction&eraseTombstones=false".to_owned(),
        ),
        (
            "DELETE",
            format!("/Intros/Show/{series}/{season}?eraseTombstones=false"),
        ),
    ] {
        let (status, _) = send(app.clone(), method, &uri, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        assert!(
            !app.intro_skipper
                .update_timestamp(again.clone())
                .await
                .unwrap(),
            "{uri} keeps the tombstone"
        );
    }
    let (status, _) = send(
        app.clone(),
        "POST",
        "/Intros/EraseTimestamps?mode=Introduction",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(app.intro_skipper.update_timestamp(again).await.unwrap());
}

/// B18/B23: 12.0's `DisabledItems` routes and 10.11's `DisabledEpisodes`
/// routes read and write the same exclusions; a disabled episode's automatic
/// segments are withheld until it is enabled again.
#[tokio::test]
async fn disabled_items_and_disabled_episodes_share_one_state() {
    let (app, seg, _, season, [a, b], movie) = with_season();
    for item in [a, b, movie] {
        app.intro_skipper
            .update_timestamp(stored(item, Mode::Credits, 900.0, 960.0))
            .await
            .unwrap();
    }
    let get = |path: String| {
        let app = app.clone();
        async move { send(app, "GET", &path, "").await.1 }
    };
    assert_eq!(get(format!("/Intros/DisabledItems/{season}")).await, "[]");

    // Disabled through the new route, read through both.
    let (status, _) = send(
        app.clone(),
        "PUT",
        &format!("/Intros/DisabledItems/{a}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let listed = format!(r#"["{}"]"#, a.simple());
    assert_eq!(get(format!("/Intros/DisabledItems/{season}")).await, listed);
    assert_eq!(
        get(format!("/Intros/DisabledEpisodes/{season}")).await,
        listed
    );
    let rows = published(&seg, a);
    assert!(rows.is_empty(), "automatic rows are withheld: {rows:?}");

    // Disabled through the old route, read through the new one; a repeat is
    // still a success.
    for _ in 0..2 {
        let (status, _) = send(
            app.clone(),
            "POST",
            "/Intros/DisabledEpisodes/Update",
            &format!(r#"{{"SeasonId":"{season}","EpisodeId":"{b}","Disabled":true}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let both = format!(r#"["{}","{}"]"#, a.simple(), b.simple());
    assert_eq!(get(format!("/Intros/DisabledItems/{season}")).await, both);

    // Enabled through each route, read through the other.
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/Intros/DisabledItems/{b}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(
        app.clone(),
        "POST",
        "/Intros/DisabledEpisodes/Update",
        &format!(r#"{{"SeasonId":"{season}","EpisodeId":"{a}","Disabled":false}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        get(format!("/Intros/DisabledEpisodes/{season}")).await,
        "[]"
    );
    assert_eq!(
        published(&seg, a),
        [(MediaSegmentType::Outro, 9_000_000_000)],
        "enabled again without re-analysis"
    );

    // A movie is its own season.
    let (status, _) = send(
        app.clone(),
        "PUT",
        &format!("/Intros/DisabledItems/{movie}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        get(format!("/Intros/DisabledItems/{movie}")).await,
        format!(r#"["{}"]"#, movie.simple())
    );

    // Only an episode or a movie can be disabled; an unknown season lists none.
    for id in [season, Uuid::from_u128(0x7f)] {
        for method in ["PUT", "DELETE"] {
            let (status, _) = send(
                app.clone(),
                method,
                &format!("/Intros/DisabledItems/{id}"),
                "",
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {id}");
        }
    }
    assert_eq!(
        get(format!("/Intros/DisabledItems/{}", Uuid::from_u128(0x7f))).await,
        "[]"
    );
}

/// `RebuildDatabaseAsync` keeps only valid segments; the editor's create needs
/// `providerId`, its delete `itemId` + `type`; a Commercial delete without a
/// published match is a 404.
#[tokio::test]
async fn editor_and_rebuild_routes_validate_like_upstream() {
    let (_seg, app) = state();
    let store = Arc::new(ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default());
    let app = app.with_intro_skipper_store(Arc::clone(&store) as _);
    let item = Uuid::from_u128(0x52);
    // As an older release stored it: analysis no longer writes one.
    let invalid = |_: &ferrofin_traits::intro_skipper::ItemRows| {
        ferrofin_traits::intro_skipper::SegmentChange {
            insert: vec![stored(item, Mode::Recap, 0.0, 0.0)],
            ..Default::default()
        }
    };
    app.intro_skipper
        .change_segments(item, &invalid)
        .await
        .unwrap();
    // A row it cannot read stops the rebuild until it may discard it.
    store.set_unreadable(true);
    let (status, body) = send(app.clone(), "POST", "/Intros/RebuildDatabase", "").await;
    assert_eq!(status, StatusCode::CONFLICT);
    let message: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        message["message"]
            .as_str()
            .is_some_and(|m| m.contains("forceCleanOnBackupFailure=true")),
        "{body}"
    );
    assert_eq!(app.intro_skipper.segments(item).await.unwrap().len(), 1);
    let (status, _) = send(
        app.clone(),
        "POST",
        "/Intros/RebuildDatabase?forceCleanOnBackupFailure=true",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let segments = app.intro_skipper.segments(item).await.unwrap();
    assert!(segments.is_empty(), "{segments:?}");

    let body = r#"{"Type":"Intro","StartTicks":0,"EndTicks":10}"#;
    let (status, _) = send(
        app.clone(),
        "POST",
        &format!("/MediaSegmentsApi/{item}"),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "providerId is [Required]");
    let segment = Uuid::from_u128(0x53);
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/MediaSegmentsApi/{segment}"),
        "",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "itemId and type are [Required]"
    );
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/MediaSegmentsApi/{segment}?itemId={item}&type=commercial"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        app,
        "DELETE",
        &format!("/MediaSegmentsApi/{segment}?itemId={item}&type=bogus"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// The plugin's `[Required]` and non-nullable query parameters go through the
/// query binder, as Jellyfin's own routes' do (gl-2161), which answers ASP.NET's
/// `ValidationProblemDetails` naming every failing member (gl-2176): absent or
/// blank, a required member is "required"; empty, a non-nullable value type
/// (`Guid itemId`, `AnalysisMode mode`, `bool eraseCache = false`) is
/// "invalid", refused before the action runs, so an empty `mode` erases
/// nothing; a value that does not convert is "not valid". Each answer is
/// Jellyfin 12.4's with Intro Skipper 12.0.8.0 (measured 2026-12-18), but for
/// the `providerId` one, which Jellyfin answers 415 for a bodiless request.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One table of every refused query, as measured.
async fn required_and_non_nullable_query_members_reach_the_binder() {
    let (_seg, app) = state();
    let item = Uuid::from_u128(0x52);
    let segment = Uuid::from_u128(0x53);
    let editor = |query: &str| format!("/MediaSegmentsApi/{segment}{query}");
    let segment_body = r#"{"Type":"Intro","StartTicks":0,"EndTicks":10}"#;
    let required = |name: &str| format!("The {name} field is required.");
    let invalid = |value: &str| format!("The value '{value}' is invalid.");
    let not_valid = |value: &str| format!("The value '{value}' is not valid.");
    for (method, uri, body, errors) in [
        (
            "DELETE",
            editor(""),
            "",
            serde_json::json!({ "type": [required("type")], "itemId": [required("itemId")] }),
        ),
        (
            "DELETE",
            editor(&format!("?itemId={item}")),
            "",
            serde_json::json!({ "type": [required("type")] }),
        ),
        (
            "DELETE",
            editor("?itemId=&type=Intro"),
            "",
            serde_json::json!({ "itemId": [invalid("")] }),
        ),
        (
            "DELETE",
            editor(&format!("?itemId={item}&type=%20")),
            "",
            serde_json::json!({ "type": [required("type")] }),
        ),
        (
            "DELETE",
            editor("?itemId=&type="),
            "",
            serde_json::json!({ "type": [required("type")], "itemId": [invalid("")] }),
        ),
        (
            "DELETE",
            editor("?itemId=garbage&type=%20"),
            "",
            serde_json::json!({ "type": [required("type")], "itemId": [not_valid("garbage")] }),
        ),
        (
            "DELETE",
            editor("?ITEMID=garbage&itemid=x"),
            "",
            serde_json::json!({ "type": [required("type")], "itemId": [not_valid("garbage,x")] }),
        ),
        (
            "POST",
            format!("/MediaSegmentsApi/{item}"),
            segment_body,
            serde_json::json!({ "providerId": [required("providerId")] }),
        ),
        (
            "POST",
            "/Intros/EraseTimestamps?mode=&eraseCache=x&eraseTombstones=".to_owned(),
            "",
            serde_json::json!({
                "mode": [invalid("")],
                "eraseCache": [not_valid("x")],
                "eraseTombstones": [invalid("")],
            }),
        ),
        (
            "POST",
            "/Intros/EraseTimestamps?mode=Nope&eraseCache=%20".to_owned(),
            "",
            serde_json::json!({ "mode": [not_valid("Nope")], "eraseCache": [invalid(" ")] }),
        ),
        // `EnumTypeModelBinder` refuses a number no `AnalysisMode` has (gl-2177),
        // beside the other members' complaints, quoting every value of the key.
        (
            "POST",
            "/Intros/EraseTimestamps?mode=99&MODE=1&eraseCache=x".to_owned(),
            "",
            serde_json::json!({ "mode": [invalid("99,1")], "eraseCache": [not_valid("x")] }),
        ),
        (
            "POST",
            "/Intros/EraseTimestamps?mode=5".to_owned(),
            "",
            serde_json::json!({ "mode": [invalid("5")] }),
        ),
        (
            "POST",
            "/Intros/RebuildDatabase?forceCleanOnBackupFailure=%20".to_owned(),
            "",
            serde_json::json!({ "forceCleanOnBackupFailure": [invalid(" ")] }),
        ),
        (
            "POST",
            "/Intros/ExcludedTimestamps/Clear?eraseTombstones=".to_owned(),
            "",
            serde_json::json!({ "eraseTombstones": [invalid("")] }),
        ),
        (
            "DELETE",
            format!("/Intros/Show/{item}/{segment}?eraseTombstones="),
            "",
            serde_json::json!({ "eraseTombstones": [invalid("")] }),
        ),
        (
            "GET",
            format!("/Episode/{item}/Segments?includeSuppressed="),
            "",
            serde_json::json!({ "includeSuppressed": [invalid("")] }),
        ),
    ] {
        let (status, answer) = send(app.clone(), method, &uri, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {answer}");
        assert_eq!(
            ferrofin_api::test_support::query_problem_errors(&answer),
            errors,
            "{method} {uri}"
        );
    }
    // Byte for byte as Jellyfin writes it, but for the `traceId`: the
    // members in model-state order (`type` before `itemId`), `'` escaped.
    let (_, answer) = send(
        app.clone(),
        "DELETE",
        &editor("?itemId=garbage&type=%20"),
        "",
    )
    .await;
    let (document, _) = answer.rsplit_once(r#","traceId":"#).expect(&answer);
    assert_eq!(
        document,
        concat!(
            r#"{"type":"https://tools.ietf.org/html/rfc9110#section-15.5.1","#,
            r#""title":"One or more validation errors occurred.","status":400,"#,
            r#""errors":{"type":["The type field is required."],"#,
            r#""itemId":["The value \u0027garbage\u0027 is not valid."]}"#
        )
    );
    // A padded id binds, as `Guid.Parse` trims it: no such segment, `404`.
    let (status, answer) = send(
        app,
        "DELETE",
        &editor(&format!("?itemId=%20{item}%20&type=Intro")),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
}

/// 12.0's `8d2b7a5`: the editor's delete of another provider's segment
/// deletes only it; the plugin's own segment of the same bounds and its
/// analysis stay.
#[tokio::test]
async fn deleting_another_providers_segment_keeps_the_plugins() {
    let (app, seg, _, _, [item, _], _) = with_season();
    let row = |id: u128| MediaSegmentDto {
        id: Uuid::from_u128(id),
        item_id: item,
        type_: MediaSegmentType::Intro,
        start_ticks: 0,
        end_ticks: 300_000_000,
    };
    seg.rows.lock().unwrap().extend([
        ("Other".to_owned(), row(0x57)),
        (ferrofin_traits::intro_skipper::provider_id(), row(0x58)),
    ]);
    app.intro_skipper
        .update_timestamp(stored(item, Mode::Introduction, 0.0, 30.0))
        .await
        .unwrap();
    app.intro_skipper
        .mark_analyzed(Mode::Introduction, &unversioned(&[item]), "h", "K")
        .await
        .unwrap();
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!(
            "/MediaSegmentsApi/{}?itemId={item}&type=Intro",
            row(0x57).id
        ),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(published(&seg, item), [(MediaSegmentType::Intro, 0)]);
    assert_eq!(seg.rows.lock().unwrap().len(), 1, "the other row went");
    assert_eq!(app.intro_skipper.segments(item).await.unwrap().len(), 1);
    assert_eq!(
        recorded(app.intro_skipper.as_ref(), Mode::Introduction, &[item]).await,
        std::collections::HashSet::from([item])
    );
}

/// Upstream binds `UpdateAnalyzerActionsRequest` through the MVC binder: an
/// object only, names and enum values (keys too) ignoring case.
#[tokio::test]
async fn analyzer_actions_bind_like_the_mvc_binder() {
    let tasks = || {
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        })
    };
    let uri = "/Intros/AnalyzerActions/UpdateSeason";
    // `VisualizationController` is `RequiresElevation`: a plain user is
    // refused on both routes.
    let user_app = build_app_as(
        Arc::new(MemSegments::default()),
        tasks(),
        Arc::new(MemConfig::default()),
        Arc::new(AuthedAuthService),
    );
    let (status, _) = send(user_app.clone(), "POST", uri, r#"{"AnalyzerActions":{}}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        user_app,
        "GET",
        &format!("/Intros/AnalyzerActions/{}", Uuid::nil()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let app = build_app_as(
        Arc::new(MemSegments::default()),
        tasks(),
        Arc::new(MemConfig::default()),
        Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
    );
    for body in [
        r#"{"id":"00000000-0000-0000-0000-000000000000","analyzerActions":{"introduction":"chromaprint","Credits":"None"}}"#,
        r#"{"Id":"00000000-0000-0000-0000-000000000000","AnalyzerActions":{"Recap":"BlackFrame"}}"#,
        // `JsonGuidConverter` reads null as the empty id.
        r#"{"Id":null,"AnalyzerActions":{}}"#,
        // The plugin UI's own request (web/src/store/api.ts, action-bar.ts).
        r#"{"id":"28c3ad34d0306759137254e7c81d74e0","analyzerActions":{"Recap":"Default","Introduction":"Chromaprint","Credits":"BlackFrame","Preview":"Chapter","Commercial":"None"}}"#,
    ] {
        let (status, _) = send(app.clone(), "POST", uri, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    for body in ["[]", "5", r#"{"AnalyzerActions":{"Nope":"Default"}}"#] {
        let (status, problem) = send(app.clone(), "POST", uri, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // gl-1673: the plugin's `[FromBody] … request` is named beside it.
        let problem: serde_json::Value = serde_json::from_str(&problem).unwrap();
        assert_eq!(
            problem["errors"]["request"],
            serde_json::json!(["The request field is required."]),
            "{body}"
        );
    }
    // `SetAnalyzerActionAsync`: each named mode is replaced, the rest kept.
    let nil = app
        .intro_skipper
        .analyzer_actions(Uuid::nil())
        .await
        .unwrap();
    assert_eq!(nil.len(), 3);
    assert_eq!(nil[&Mode::Introduction], Action::Chromaprint);
    assert_eq!(nil[&Mode::Credits], Action::None);
    assert_eq!(nil[&Mode::Recap], Action::BlackFrame);
    let ui = Uuid::parse_str("28c3ad34d0306759137254e7c81d74e0").unwrap();
    let ui = app.intro_skipper.analyzer_actions(ui).await.unwrap();
    assert_eq!(ui[&Mode::Preview], Action::Chapter);
    assert_eq!(ui[&Mode::Commercial], Action::None);
}

/// `POST /FileTransformation/RegisterTransformation` registers a callback that
/// rewrites the JavaScript served to every browser, and each accepted
/// registration is retained for the life of the process in a registry nothing
/// sweeps. Upstream gates it with `Policies.RequiresElevation`; this port took a
/// bare `RequireAuth`, which let any authenticated account grow that registry —
/// measured at +157 MB of RssAnon over 150 requests carrying 1 MB of strings
/// each, linearly and with no plateau.
/// Upstream's plugin controllers are `RequiresElevation` (class-level on
/// `VisualizationController`, `SegmentEditorController` and
/// `TroubleshootingController`; per action on `SkipButtonCssController` and the
/// writes of `SkipIntroController`). Only the two episode reads are plain
/// `[Authorize]`.
#[tokio::test]
async fn plugin_routes_are_elevated_as_upstream() {
    let user_app = build_app_as(
        Arc::new(MemSegments::default()),
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        }),
        Arc::new(MemConfig::default()),
        Arc::new(AuthedAuthService),
    );
    let id = Uuid::from_u128(1);
    for (method, uri) in [
        ("POST", format!("/Episode/{id}/Timestamps")),
        ("POST", "/Intros/EraseTimestamps".to_owned()),
        ("POST", "/Intros/RebuildDatabase".to_owned()),
        ("POST", "/Intros/RecheckAnalysis".to_owned()),
        ("GET", "/MediaSegmentsApi".to_owned()),
        ("POST", format!("/MediaSegmentsApi/{id}")),
        ("DELETE", format!("/MediaSegmentsApi/{id}")),
        ("POST", "/SkipButtonCss/InjectCss".to_owned()),
        ("POST", "/SkipButtonCss/UpdateSkipDuration".to_owned()),
        ("GET", "/IntroSkipper".to_owned()),
        ("GET", "/IntroSkipper/SupportBundle".to_owned()),
        ("GET", "/IntroSkipper/SupportBundle/Json".to_owned()),
        ("POST", "/IntroSkipper/Configuration/Reset".to_owned()),
        ("GET", format!("/Intros/AnalyzerActions/{id}")),
        ("POST", "/Intros/AnalyzerActions/UpdateSeason".to_owned()),
        ("GET", format!("/Intros/Show/{id}/{id}")),
        ("DELETE", format!("/Intros/Show/{id}/{id}")),
        ("POST", format!("/Intros/ScanSeason/{id}/{id}")),
        ("GET", "/Intros/ScanStatus".to_owned()),
        ("GET", format!("/Intros/ScanStatus/{id}")),
        ("GET", format!("/Intros/AnalysisOverrides/{id}")),
        ("POST", "/Intros/AnalysisOverrides/UpdateSeason".to_owned()),
        (
            "POST",
            "/FileTransformation/RegisterTransformation".to_owned(),
        ),
        ("GET", format!("/Intros/DisabledEpisodes/{id}")),
        ("POST", "/Intros/DisabledEpisodes/Update".to_owned()),
        ("GET", format!("/Intros/DisabledItems/{id}")),
        ("PUT", format!("/Intros/DisabledItems/{id}")),
        ("DELETE", format!("/Intros/DisabledItems/{id}")),
        ("DELETE", format!("/Intros/Show/{id}")),
        ("POST", "/Intros/ExcludedTimestamps/Clear".to_owned()),
        ("GET", format!("/Episode/{id}/Segments")),
        ("POST", format!("/Episode/{id}/Segments")),
        ("PUT", format!("/Episode/{id}/Segments/{id}")),
        ("DELETE", format!("/Episode/{id}/Segments/{id}")),
        ("POST", format!("/Episode/{id}/Segments/{id}/Restore")),
        ("GET", format!("/MediaSegmentsApi/{id}")),
        ("PUT", format!("/MediaSegmentsApi/{id}")),
    ] {
        let (status, _) = send(user_app.clone(), method, &uri, "{}").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
}

/// An administrator whose account may not connect from outside the local
/// network.
fn admin_without_remote_access() -> FixedAuth {
    FixedAuth(ferrofin_traits::options::AuthorizationInfo {
        is_authenticated: true,
        user: Some(Arc::new(ferrofin_api::test_support::sample_user())),
        user_policy: Some(Arc::new(ferrofin_model::users::UserPolicy {
            is_administrator: true,
            ..Default::default()
        })),
        ..Default::default()
    })
}

/// `SkipIntroController` is `[Authorize]` too, so its four elevated writes
/// also run the default policy: an administrator who may not connect remotely
/// is refused them from a remote address. Bare elevation, as on
/// `TroubleshootingController`, does not check remote access.
#[tokio::test]
async fn skip_intro_writes_check_remote_access_as_upstream() {
    let app = build_app_over(
        Arc::new(ferrofin_api::test_support::ItemsLibrary(Vec::new())),
        Arc::new(MemSegments::default()),
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        }),
        Arc::new(MemConfig::default()),
        Arc::new(admin_without_remote_access()),
    );
    let id = Uuid::from_u128(1);
    for (method, uri, want) in [
        (
            "POST",
            format!("/Episode/{id}/Timestamps"),
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            "/Intros/EraseTimestamps".to_owned(),
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            "/Intros/RebuildDatabase".to_owned(),
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            "/Intros/RecheckAnalysis".to_owned(),
            StatusCode::FORBIDDEN,
        ),
        ("GET", "/IntroSkipper".to_owned(), StatusCode::OK),
        // `SegmentsController` is `[Authorize]` with elevation per action;
        // `SegmentEditorController` is elevation alone.
        (
            "GET",
            format!("/Episode/{id}/Segments"),
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            format!("/Episode/{id}/Segments"),
            StatusCode::FORBIDDEN,
        ),
        (
            "PUT",
            format!("/Episode/{id}/Segments/{id}"),
            StatusCode::FORBIDDEN,
        ),
        (
            "DELETE",
            format!("/Episode/{id}/Segments/{id}"),
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            format!("/Episode/{id}/Segments/{id}/Restore"),
            StatusCode::FORBIDDEN,
        ),
        (
            "GET",
            format!("/MediaSegmentsApi/{id}"),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                "203.0.113.9:40000".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::from("{}"))
            .unwrap();
        let status = create_router(app.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status();
        assert_eq!(status, want, "{method} {uri}");
    }
}

#[tokio::test]
async fn register_transformation_requires_an_administrator() {
    let seg = Arc::new(MemSegments::default());
    let tasks = Arc::new(MemTasks {
        running: false,
        started: Mutex::new(Vec::new()),
    });
    let config = Arc::new(MemConfig::default());

    // A plain authenticated user (no admin policy, not an API key) is refused.
    let user_app = build_app_as(
        seg.clone(),
        tasks.clone(),
        config.clone(),
        Arc::new(AuthedAuthService),
    );
    let (status, _) = send(
        user_app,
        "POST",
        "/FileTransformation/RegisterTransformation",
        "{}",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An elevated caller still reaches the handler and gets upstream's `Ok()`.
    let admin_app = build_app_as(
        seg,
        tasks,
        config,
        Arc::new(ferrofin_api::test_support::ApiKeyAuthService),
    );
    let (status, _) = send(
        admin_app,
        "POST",
        "/FileTransformation/RegisterTransformation",
        "{}",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn inject_css_writes_import_and_duration_then_updates() {
    let seg = Arc::new(MemSegments::default());
    let config = Arc::new(MemConfig::default());
    let app = build_app(
        seg,
        Arc::new(MemTasks {
            running: false,
            started: Mutex::new(Vec::new()),
        }),
        config.clone(),
    )
    .with_intro_skipper_analysis(Arc::new(FakeAnalysis::default()));

    // Update-only with no prior injection is a no-op success (nothing to update).
    let (status, _) = send(app.clone(), "POST", "/SkipButtonCss/UpdateSkipDuration", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(config.branding.lock().unwrap().custom_css.is_none());

    // Inject writes the import + the duration variable (the settings' delay, 11).
    let (status, _) = send(app.clone(), "POST", "/SkipButtonCss/InjectCss", "").await;
    assert_eq!(status, StatusCode::OK);
    let css = config.branding.lock().unwrap().custom_css.clone().unwrap();
    assert!(css.contains("intro-skipper-css"), "import injected");
    assert!(
        css.contains("--skip-hide-duration: 11s;"),
        "duration from plugin config"
    );

    // A second inject is idempotent (import already present).
    let (status, _) = send(app, "POST", "/SkipButtonCss/InjectCss", "").await;
    assert_eq!(status, StatusCode::OK);
    let css2 = config.branding.lock().unwrap().custom_css.clone().unwrap();
    assert_eq!(css2.matches("intro-skipper-css").count(), 1);
}

/// One request with extra headers: `(status, headers, body)`.
async fn exchange(
    app: AppState,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Emby-Token", "tok")
        .header("content-type", "application/json");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let resp = create_router(app)
        .oneshot(req.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"))
}

/// The plugin's published rows of `item`, as `(type, start ticks, id)`.
fn published_ids(seg: &MemSegments, item: Uuid) -> Vec<(MediaSegmentType, i64, Uuid)> {
    let mut rows: Vec<_> = seg
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, s)| *p == ferrofin_traits::intro_skipper::provider_id() && s.item_id == item)
        .map(|(_, s)| (s.type_, s.start_ticks, s.id))
        .collect();
    rows.sort_by_key(|row| row.1);
    rows
}

/// An analysed segment under hash `h`.
fn analysed(
    item: Uuid,
    mode: Mode,
    start: f64,
    end: f64,
) -> ferrofin_traits::intro_skipper::StoredSegment {
    ferrofin_traits::intro_skipper::StoredSegment {
        source: ferrofin_model::intro_skipper::SegmentSource::Chromaprint,
        config_hash: "h".to_owned(),
        ..stored(item, mode, start, end)
    }
}

/// B17 (12.0's `SegmentsController`, `b8908d5`): an episode's segments are
/// listed, added, moved, re-typed, deleted and restored by id, and each
/// published segment carries the id the routes show it by; a re-type moves
/// it to the new type in `MediaSegments`.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One episode's whole editing session.
async fn the_plural_segments_api_edits_an_episode_by_segment_id() {
    let (app, seg, _, season, [a, b], movie) = with_season();
    app.intro_skipper
        .update_timestamp(analysed(a, Mode::Introduction, 10.0, 60.0))
        .await
        .unwrap();
    app.intro_skipper
        .mark_analyzed(Mode::Introduction, &unversioned(&[a, b]), "h", "K")
        .await
        .unwrap();
    let get = |uri: String| {
        let app = app.clone();
        async move { send(app, "GET", &uri, "").await }
    };
    let (status, body) = get(format!("/Episode/{a}/Segments")).await;
    assert_eq!(status, StatusCode::OK);
    let list = json(&body);
    assert_eq!(list.as_array().unwrap().len(), 1, "{body}");
    assert_eq!(list[0]["Type"], "Introduction");
    assert_eq!(list[0]["Start"], 10.0);
    assert_eq!(list[0]["End"], 60.0);
    assert_eq!(list[0]["Source"], "Chromaprint");
    assert_eq!(list[0]["Suppressed"], false);
    let intro = list[0]["Id"].as_str().unwrap().to_owned();
    // `MediaItemHelper.FindSupported`: a season or an unknown item is `NotFound()`.
    for id in [season, Uuid::from_u128(0x99)] {
        let (status, body) = get(format!("/Episode/{id}/Segments")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(json(&body)["title"], "Not Found");
    }
    let (status, body) = get(format!("/Episode/{movie}/Segments")).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));

    // Add a Commercial: `201` with a `Location` of the item's segments.
    let (status, headers, body) = exchange(
        app.clone(),
        "POST",
        &format!("/Episode/{a}/Segments"),
        &[],
        r#"{"type":"Commercial","start":100,"end":"120"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        headers["location"],
        format!("/Episode/{}/Segments", a.hyphenated()).as_str()
    );
    let created = json(&body);
    assert_eq!(created["Source"], "User");
    let commercial = created["Id"].as_str().unwrap().to_owned();
    let ids: Vec<String> = published_ids(&seg, a)
        .iter()
        .map(|(_, _, id)| id.simple().to_string())
        .collect();
    assert_eq!(ids, [intro.clone(), commercial.clone()]);
    // A second Introduction is added beside the first, as 12.0 keeps several.
    let (status, body) = send(
        app.clone(),
        "POST",
        &format!("/Episode/{a}/Segments"),
        r#"{"Type":0,"Start":200,"End":230}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second = json(&body)["Id"].as_str().unwrap().to_owned();
    assert_eq!(published_ids(&seg, a).len(), 3);
    for (request, want) in [
        (
            r#"{"Type":"Recap","Start":30,"End":30}"#,
            r#""Start must be non-negative and End must be after Start.""#,
        ),
        (
            r#"{"Type":"Recap","Start":-5,"End":20}"#,
            r#""Start must be non-negative and End must be after Start.""#,
        ),
        (
            r#"{"Type":999,"Start":10,"End":20}"#,
            r#""Unknown segment type \u0027999\u0027.""#,
        ),
    ] {
        let (status, body) = send(
            app.clone(),
            "POST",
            &format!("/Episode/{a}/Segments"),
            request,
        )
        .await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::BAD_REQUEST, want),
            "{request}"
        );
    }
    // `Type` is `[JsonRequired]`: the body does not bind.
    let (status, body) = send(
        app.clone(),
        "POST",
        &format!("/Episode/{a}/Segments"),
        r#"{"Start":10,"End":20}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json(&body)["errors"]["request"],
        serde_json::json!(["The request field is required."])
    );
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/Episode/{a}/Segments/{second}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // `b8908d5`: the Introduction re-typed as a Recap moves in `MediaSegments`
    // and leaves its analysed range as a tombstone.
    let (status, body) = send(
        app.clone(),
        "PUT",
        &format!("/Episode/{a}/Segments/{intro}"),
        r#"{"Type":"Recap","Start":10,"End":60}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let recap = json(&body);
    assert_eq!(
        (&recap["Type"], &recap["Source"]),
        (&"Recap".into(), &"User".into())
    );
    let recap = recap["Id"].as_str().unwrap().to_owned();
    let types: Vec<_> = published_ids(&seg, a).iter().map(|row| row.0).collect();
    assert_eq!(
        types,
        [MediaSegmentType::Recap, MediaSegmentType::Commercial]
    );
    let (_, body) = get(format!("/Episode/{a}/Segments?includeSuppressed=true")).await;
    let list = json(&body);
    assert_eq!(list[0]["Id"], intro.as_str(), "{body}");
    assert_eq!(list[0]["Suppressed"], true);
    assert_eq!(list.as_array().unwrap().len(), 3);
    let (status, _) = send(
        app.clone(),
        "PUT",
        &format!("/Episode/{a}/Segments/{intro}"),
        r#"{"Start":1,"End":2}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a tombstone is not updated");
    // A move without `Type` keeps the mode.
    let (status, body) = send(
        app.clone(),
        "PUT",
        &format!("/Episode/{a}/Segments/{recap}"),
        r#"{"Start":5,"End":60}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["Type"], "Recap");
    let recap = json(&body)["Id"].as_str().unwrap().to_owned();

    // Restore brings the analysed Introduction back with its source, and
    // counts the item analysed again under the hash it carried; a second
    // restore, or one of a live segment, finds nothing.
    let both = [a, b];
    let listed = || recorded(app.intro_skipper.as_ref(), Mode::Introduction, &both);
    app.intro_skipper
        .clear_analysis(Some(Mode::Introduction), &[a])
        .await
        .unwrap();
    let restore = format!("/Episode/{a}/Segments/{intro}/Restore");
    let (status, body) = send(app.clone(), "POST", &restore, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let restored = json(&body);
    assert_eq!(restored["Source"], "Chromaprint");
    assert_eq!(restored["Suppressed"], false);
    assert_eq!(restored["Id"], intro.as_str());
    assert_eq!(listed().await, std::collections::HashSet::from([a, b]));
    let rearmed =
        &app.intro_skipper.analysis_records(&[a]).await.unwrap()[&(a, Mode::Introduction)];
    assert_eq!(
        (rearmed.config_hash.as_str(), rearmed.keep_hash.as_deref()),
        ("h", None),
        "re-armed under the segment's hash, without a keep hash"
    );
    for uri in [
        restore.clone(),
        format!("/Episode/{a}/Segments/{recap}/Restore"),
    ] {
        let (status, _) = send(app.clone(), "POST", &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    // Deleting it reopens its mode; restored again it carries no hash (the
    // restore dropped it), so the item stays to be analysed.
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/Episode/{a}/Segments/{intro}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(listed().await, std::collections::HashSet::from([b]));
    let (status, _) = send(app.clone(), "POST", &restore, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed().await, std::collections::HashSet::from([b]));

    // A user's segment goes for good: deleted twice, or an unknown id, is `404`.
    let delete = format!("/Episode/{a}/Segments/{commercial}");
    let (status, _) = send(app.clone(), "DELETE", &delete, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for uri in [
        delete,
        format!("/Episode/{a}/Segments/{}", Uuid::from_u128(5)),
    ] {
        let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    let types: Vec<_> = published_ids(&seg, a).iter().map(|row| row.0).collect();
    assert_eq!(types, [MediaSegmentType::Recap, MediaSegmentType::Intro]);
}

/// `CreateSegment_DoesNotPush_WhenUpdateMediaSegmentsDisabled`: with
/// `UpdateMediaSegments` off a change is saved but not published, and answers
/// `202` with the change.
#[tokio::test]
async fn a_change_answers_accepted_while_publishing_is_off() {
    let (app, seg, _, _, [a, _], _) = with_season();
    let app = app.with_intro_skipper_analysis(Arc::new(FakeAnalysis {
        publish_off: true.into(),
        ..FakeAnalysis::default()
    }));
    let (status, body) = send(
        app.clone(),
        "POST",
        &format!("/Episode/{a}/Segments"),
        r#"{"Type":"Introduction","Start":5,"End":30}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let accepted = json(&body);
    assert_eq!(accepted["ChangeStatus"], "Accepted");
    assert_eq!(accepted["Projection"], "Skipped");
    assert_eq!(accepted["Segments"][0]["Type"], "Introduction");
    let rows = published_ids(&seg, a);
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(app.intro_skipper.segments(a).await.unwrap().len(), 1);
}

/// 12.0's editor image (`SegmentEditorController`): `GET` lists every
/// segment, a disabled item's analysed ones too, under the revision as its
/// `ETag`; `PUT` replaces the image only under that revision, keeps the rows
/// it names, tombstones the analysed ones it leaves out and reopens the item.
#[tokio::test]
#[allow(clippy::too_many_lines)] // Every refusal of the replace, in order.
async fn the_editor_image_is_replaced_under_its_revision() {
    let (app, seg, _, season, [a, b], _) = with_season();
    for (mode, start, end) in [
        ("Introduction", 10, 20),
        ("Introduction", 22, 28),
        ("Commercial", 30, 40),
    ] {
        let (status, _) = send(
            app.clone(),
            "POST",
            &format!("/Episode/{a}/Segments"),
            &format!(r#"{{"Type":"{mode}","Start":{start},"End":{end}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    app.intro_skipper
        .update_timestamp(analysed(a, Mode::Credits, 50.0, 60.0))
        .await
        .unwrap();
    app.intro_skipper
        .mark_analyzed(Mode::Credits, &unversioned(&[a, b]), "h", "K")
        .await
        .unwrap();
    app.intro_skipper
        .set_excluded(season, a, true)
        .await
        .unwrap();
    let uri = format!("/MediaSegmentsApi/{a}");
    let (status, headers, body) = exchange(app.clone(), "GET", &uri, &[], "").await;
    assert_eq!(status, StatusCode::OK);
    let image = json(&body);
    let types: Vec<_> = image
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["Type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(types, ["Intro", "Intro", "Outro", "Commercial"], "{body}");
    assert_eq!(image[0]["StartTicks"], 100_000_000);
    let read = headers["etag"].to_str().unwrap().to_owned();
    assert_eq!(read.len(), 66, "{read}");

    let put = |if_match: Option<String>, body: String| {
        let (app, uri) = (app.clone(), uri.clone());
        async move {
            let headers: Vec<(&str, &str)> = if_match
                .as_deref()
                .map(|value| ("If-Match", value))
                .into_iter()
                .collect();
            exchange(app, "PUT", &uri, &headers, &body).await
        }
    };
    let row = |id: &serde_json::Value, kind: &str, start: i64, end: i64| serde_json::json!({"Id": id, "ItemId": a.simple().to_string(), "Type": kind, "StartTicks": start, "EndTicks": end});
    let keep = serde_json::json!([
        row(&image[0]["Id"], "Intro", 100_000_000, 200_000_000),
        row(&image[1]["Id"], "Intro", 220_000_000, 280_000_000),
        row(
            &serde_json::Value::Null,
            "Commercial",
            300_000_000,
            400_000_000
        ),
        row(&serde_json::Value::Null, "Outro", 700_000_000, 800_000_000),
    ])
    .to_string();
    for (if_match, body, want, message) in [
        (
            None,
            keep.clone(),
            StatusCode::PRECONDITION_REQUIRED,
            r#""If-Match is required; read the item before replacing its segments.""#,
        ),
        (
            Some("nope".to_owned()),
            keep.clone(),
            StatusCode::BAD_REQUEST,
            r#""If-Match must contain a valid entity-tag list returned by GET /MediaSegmentsApi/{itemId}.""#,
        ),
        (
            Some(read.clone()),
            "[null]".to_owned(),
            StatusCode::BAD_REQUEST,
            r#""Every segment must be non-null.""#,
        ),
        (
            Some(read.clone()),
            format!(r#"[{{"ItemId":"{b}","Type":"Intro","StartTicks":0,"EndTicks":1}}]"#),
            StatusCode::BAD_REQUEST,
            r#""Every segment must belong to the requested item.""#,
        ),
        (
            Some(read.clone()),
            r#"[{"StartTicks":0,"EndTicks":1}]"#.to_owned(),
            StatusCode::BAD_REQUEST,
            r#""Unknown segment type \u0027Unknown\u0027.""#,
        ),
        (
            Some(read.clone()),
            r#"[{"Type":"Intro","StartTicks":5,"EndTicks":5}]"#.to_owned(),
            StatusCode::BAD_REQUEST,
            r#""EndTicks must be after StartTicks and both must be non-negative.""#,
        ),
        (
            Some(read.clone()),
            serde_json::json!([image[0].clone(), image[0].clone()]).to_string(),
            StatusCode::BAD_REQUEST,
            r#""Invalid mode, tick range, or duplicate segment ID.""#,
        ),
        (
            Some(r#""stale", W/"weak""#.to_owned()),
            keep.clone(),
            StatusCode::PRECONDITION_FAILED,
            r#""The segment image has changed since it was read.""#,
        ),
    ] {
        let (status, _, body) = put(if_match.clone(), body).await;
        assert_eq!((status, body.as_str()), (want, message), "{if_match:?}");
    }
    assert_eq!(
        app.intro_skipper.segments(a).await.unwrap().len(),
        4,
        "nothing changed"
    );

    let (status, headers, body) = put(Some(format!(r#"W/"x", {read}"#)), keep.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let saved = json(&body);
    assert_eq!(saved.as_array().unwrap().len(), 4);
    assert_eq!(saved[0]["Id"], image[0]["Id"]);
    assert_eq!(saved[1]["Id"], image[1]["Id"]);
    assert_eq!(saved[2]["Type"], "Outro");
    assert_eq!(saved[2]["StartTicks"], 700_000_000);
    let written = headers["etag"].to_str().unwrap().to_owned();
    assert_ne!(written, read);
    let (_, again, _) = exchange(app.clone(), "GET", &uri, &[], "").await;
    assert_eq!(again["etag"].to_str().unwrap(), written);
    let (_, body) = send(
        app.clone(),
        "GET",
        &format!("/Episode/{a}/Segments?includeSuppressed=true"),
        "",
    )
    .await;
    let tombstones: Vec<_> = json(&body)
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["Suppressed"] == true)
        .map(|s| (s["Type"].clone(), s["Start"].clone()))
        .collect();
    assert_eq!(tombstones, [("Credits".into(), 50.0.into())]);
    assert_eq!(
        recorded(app.intro_skipper.as_ref(), Mode::Credits, &[a, b]).await,
        std::collections::HashSet::from([b]),
        "the image reopens the item"
    );
    // The disabled item publishes only what is the user's: all of it now.
    assert_eq!(published_ids(&seg, a).len(), 4);
    let (status, _, _) = put(Some(read), keep).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "the read is stale");
    let (status, _, body) = put(Some("*".to_owned()), "[]".to_owned()).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));
    let left = app.intro_skipper.segments(a).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
}

/// 12.0's editor delete, correlated arm: the id the editor read names the
/// plugin's own segment, which its published row shares; a type that
/// contradicts it is `400`, a tombstone already deleted is `200`.
#[tokio::test]
async fn the_editor_delete_reaches_the_segment_its_id_names() {
    let (app, seg, _, _, [a, _], _) = with_season();
    app.intro_skipper
        .update_timestamp(analysed(a, Mode::Introduction, 10.0, 60.0))
        .await
        .unwrap();
    let (_, body) = send(app.clone(), "GET", &format!("/MediaSegmentsApi/{a}"), "").await;
    let id = json(&body)[0]["Id"].as_str().unwrap().to_owned();
    let id = Uuid::parse_str(&id).unwrap();
    let (status, body) = send(
        app.clone(),
        "DELETE",
        &format!("/MediaSegmentsApi/{id}?itemId={a}&type=Outro"),
        "",
    )
    .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            format!(
                r#""Segment \u0027{}\u0027 is Intro, not the requested type \u0027Outro\u0027.""#,
                id.hyphenated()
            )
        )
    );
    // An empty segment or item id addresses nothing (`EmptySegmentId`,
    // `EmptyItemId`), and deletes nothing.
    for uri in [
        format!("/MediaSegmentsApi/{}?itemId={a}&type=Intro", Uuid::nil()),
        format!("/MediaSegmentsApi/{id}?itemId={}&type=Intro", Uuid::nil()),
    ] {
        let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(app.intro_skipper.segments(a).await.unwrap().len(), 1);
    for _ in 0..2 {
        let (status, _) = send(
            app.clone(),
            "DELETE",
            &format!("/MediaSegmentsApi/{id}?itemId={a}&type=intro"),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let rows = published_ids(&seg, a);
    assert!(rows.is_empty(), "{rows:?}");
    let rows = app.intro_skipper.item_rows(a).await.unwrap();
    assert_eq!(rows.tombstones.len(), 1, "{rows:?}");
}

/// `POST /MediaSegmentsApi/{itemId}` with a segment, as the 10.11-era editor
/// posts one: `(status, body)`.
async fn post_editor_segment(app: &AppState, item: Uuid, body: &str) -> (StatusCode, String) {
    send(
        app.clone(),
        "POST",
        &format!("/MediaSegmentsApi/{item}?providerId=IntroSkipper"),
        body,
    )
    .await
}

/// The item's segments as `(mode, start, end, source)`, by mode then start.
async fn tier(app: &AppState, item: Uuid) -> Vec<(String, f64, f64, String)> {
    let (_, body) = send(app.clone(), "GET", &format!("/Episode/{item}/Segments"), "").await;
    json(&body)
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["Type"].as_str().unwrap().to_owned(),
                row["Start"].as_f64().unwrap(),
                row["End"].as_f64().unwrap(),
                row["Source"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// B17, 12.0's `CreateSegmentAsync` through the change path (PR 949, additive
/// since PR 1067): rows posted one at a time, or at the same time, are all
/// kept and published; an analysed segment on exactly a posted range becomes
/// the user's; a row posted again answers `200` and adds nothing. 12.0's
/// refusals: `NotFound()` for an item that is not an episode or movie, then
/// the bounds, then the type.
#[tokio::test]
async fn editor_posts_one_row_at_a_time_keep_every_row() {
    let (app, seg, _, season, [a, _], _) = with_season();
    app.intro_skipper
        .update_timestamp(analysed(a, Mode::Introduction, 0.0, 10.0))
        .await
        .unwrap();
    for (start, end) in [(0, 10), (20, 30), (20, 30)] {
        let body = format!(
            r#"{{"Type":"Intro","StartTicks":{},"EndTicks":{}}}"#,
            start * 10_000_000,
            end * 10_000_000
        );
        let (status, body) = post_editor_segment(&app, a, &body).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
    }
    let (first, second) = tokio::join!(
        post_editor_segment(
            &app,
            a,
            r#"{"Type":"Commercial","StartTicks":400000000,"EndTicks":450000000}"#
        ),
        post_editor_segment(
            &app,
            a,
            r#"{"Type":"Commercial","StartTicks":500000000,"EndTicks":550000000}"#
        ),
    );
    assert_eq!((first.0, second.0), (StatusCode::OK, StatusCode::OK));
    let user = |mode: &str, start, end| (mode.to_owned(), start, end, "User".to_owned());
    assert_eq!(
        tier(&app, a).await,
        [
            user("Introduction", 0.0, 10.0),
            user("Introduction", 20.0, 30.0),
            user("Commercial", 40.0, 45.0),
            user("Commercial", 50.0, 55.0),
        ]
    );
    assert_eq!(
        published(&seg, a),
        [
            (MediaSegmentType::Intro, 0),
            (MediaSegmentType::Intro, 200_000_000),
            (MediaSegmentType::Commercial, 400_000_000),
            (MediaSegmentType::Commercial, 500_000_000),
        ]
    );

    for (item, body, want) in [
        (
            season,
            r#"{"Type":"Intro","StartTicks":0,"EndTicks":10}"#,
            StatusCode::NOT_FOUND,
        ),
        (
            a,
            r#"{"Type":"Unknown","StartTicks":10,"EndTicks":10}"#,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _) = post_editor_segment(&app, item, body).await;
        assert_eq!(status, want, "{body}");
    }
    for (body, want) in [
        (
            r#"{"Type":"Intro","StartTicks":-1,"EndTicks":10}"#,
            r#""EndTicks must be after StartTicks and both must be non-negative.""#,
        ),
        (
            r#"{"StartTicks":0,"EndTicks":10}"#,
            r#""Unknown segment type \u0027Unknown\u0027.""#,
        ),
    ] {
        let (status, body) = post_editor_segment(&app, a, body).await;
        assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, want));
    }
    assert_eq!(tier(&app, a).await.len(), 4);
}

/// PR 949's `UpdateTimestampsAsync_*`: each slot replaces every segment of
/// its mode with the user's (`CommercialSlot_ReplacesAllStoredCommercials`),
/// other modes untouched; no valid slot changes nothing; publishing skipped
/// (`MirrorDisabled_StoresSegmentWithoutJellyfinWrite`) or failed
/// (`MirrorFailure_ReportsAcceptedPending_AndKeepsStoredSegment`) answers
/// `202`, the segment stored; a season is `NotFound()`.
#[tokio::test]
async fn the_timestamps_post_replaces_each_slots_mode() {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    for segment in [
        analysed(a, Mode::Commercial, 300.0, 330.0),
        analysed(a, Mode::Commercial, 600.0, 630.0),
        analysed(a, Mode::Introduction, 10.0, 20.0),
    ] {
        app.intro_skipper.update_timestamp(segment).await.unwrap();
    }
    let post = |app: AppState, item: Uuid, body: &'static str| async move {
        send(app, "POST", &format!("/Episode/{item}/Timestamps"), body).await
    };
    let (status, body) = post(app.clone(), a, r#"{"Commercial":{"Start":400,"End":430}}"#).await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    let (status, _) = post(app.clone(), a, r#"{"Commercial":{"Start":400,"End":430}}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "posted again");
    assert_eq!(
        tier(&app, a).await,
        [
            (
                "Introduction".to_owned(),
                10.0,
                20.0,
                "Chromaprint".to_owned()
            ),
            ("Commercial".to_owned(), 400.0, 430.0, "User".to_owned()),
        ]
    );
    let rows = app.intro_skipper.item_rows(a).await.unwrap();
    assert!(rows.tombstones.is_empty(), "{rows:?}");
    assert_eq!(
        published(&seg, a),
        [
            (MediaSegmentType::Intro, 100_000_000),
            (MediaSegmentType::Commercial, 4_000_000_000),
        ]
    );
    // `Segment.Start` and `Segment.End` are plain doubles: an absent one is 0.
    let (status, body) = post(app.clone(), a, r#"{"Recap":{"End":30}}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let recap = ("Recap".to_owned(), 0.0, 30.0, "User".to_owned());
    assert!(tier(&app, a).await.contains(&recap));
    for body in [
        "{}",
        r#"{"Recap":{"Start":30}}"#,
        r#"{"Recap":{"Start":30,"End":30},"Preview":{"Start":-1,"End":5}}"#,
    ] {
        let (status, _) = post(app.clone(), b, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let rows = tier(&app, b).await;
    assert!(rows.is_empty(), "{rows:?}");
    let (status, _) = post(app.clone(), season, "{}").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, body) = post(app.clone(), b, r#"{"Introduction":{"Start":10,"End":20}}"#).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(json(&body)["Projection"], "Skipped");
    assert_eq!(json(&body)["Segments"][0]["Source"], "User");
    let rows = published(&seg, b);
    assert!(rows.is_empty(), "{rows:?}");
    analysis
        .publish_off
        .store(false, std::sync::atomic::Ordering::SeqCst);
    seg.failing.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, body) = post(app.clone(), b, r#"{"Credits":{"Start":900,"End":960}}"#).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(json(&body)["Projection"], "Pending");
    assert_eq!(tier(&app, b).await.len(), 2, "the segment stays stored");
}

/// PR 949's `DisabledItems_RefreshFailureKeeps{Disable,Enable}_AndReportsAcceptedPending`:
/// the toggle's flag stands whatever its publish does; a failed publish
/// answers `202` `Pending`, one skipped while `UpdateMediaSegments` is off
/// `202` `Skipped` with the segments the item now serves (a disabled one's
/// user-provided ones); a toggle that changes nothing answers `204`. 10.11's
/// `DisabledEpisodes/Update` answers the same.
#[tokio::test]
async fn the_toggle_keeps_its_flag_whatever_publishing_does() {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    let user = ferrofin_traits::intro_skipper::StoredSegment {
        is_user_provided: true,
        source: ferrofin_model::intro_skipper::SegmentSource::User,
        ..stored(a, Mode::Recap, 0.0, 20.0)
    };
    for segment in [analysed(a, Mode::Credits, 900.0, 960.0), user] {
        app.intro_skipper.update_timestamp(segment).await.unwrap();
    }
    let disabled = || async {
        app.intro_skipper
            .disabled_items(&[a, b])
            .await
            .unwrap()
            .len()
    };
    seg.failing.store(true, std::sync::atomic::Ordering::SeqCst);
    for (method, count) in [("PUT", 1), ("DELETE", 0)] {
        let (status, body) = send(
            app.clone(),
            method,
            &format!("/Intros/DisabledItems/{a}"),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{method}");
        assert_eq!(json(&body)["Projection"], "Pending");
        assert_eq!(disabled().await, count, "{method}");
    }
    seg.failing
        .store(false, std::sync::atomic::Ordering::SeqCst);

    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let off = app.clone();
    let (status, body) = send(
        off.clone(),
        "PUT",
        &format!("/Intros/DisabledItems/{a}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let accepted = json(&body);
    assert_eq!(accepted["ChangeStatus"], "Accepted");
    assert_eq!(accepted["Projection"], "Skipped");
    let served = accepted["Segments"].as_array().unwrap();
    assert_eq!(served.len(), 1, "{body}");
    assert_eq!(served[0]["Type"], "Recap");
    let (status, body) = send(
        off.clone(),
        "PUT",
        &format!("/Intros/DisabledItems/{a}"),
        "",
    )
    .await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    for (disable, want) in [
        (true, StatusCode::ACCEPTED),
        (true, StatusCode::NO_CONTENT),
        (false, StatusCode::ACCEPTED),
    ] {
        let (status, _) = send(
            off.clone(),
            "POST",
            "/Intros/DisabledEpisodes/Update",
            &format!(r#"{{"SeasonId":"{season}","EpisodeId":"{b}","Disabled":{disable}}}"#),
        )
        .await;
        assert_eq!(status, want, "disable {disable}");
    }
    assert_eq!(disabled().await, 1);
}

/// PR 949's `DeleteSegment_Keeps*` cases: a delete stands when publishing it
/// fails, through the plural API (`KeepsTombstone_WhenJellyfinProjectionFails`)
/// and the editor's delete, by the id the plugin shares
/// (`KeepsAuthoritativeDelete_WhenProjectionFails`) or by an older published
/// row's id (`KeepsTombstone_WhenUncorrelatedJellyfinDeleteFails`): `202`
/// `Pending`, an analysed segment left as a tombstone, no rollback.
#[tokio::test]
async fn a_delete_stands_when_publishing_it_fails() {
    let (app, seg, _, _, [a, b], movie) = with_season();
    for segment in [
        analysed(a, Mode::Introduction, 10.0, 60.0),
        analysed(b, Mode::Introduction, 10.0, 60.0),
        ferrofin_traits::intro_skipper::StoredSegment {
            is_user_provided: true,
            source: ferrofin_model::intro_skipper::SegmentSource::User,
            ..stored(movie, Mode::Introduction, 100.0, 160.0)
        },
    ] {
        app.intro_skipper.update_timestamp(segment).await.unwrap();
    }
    let id_of = |item: Uuid| {
        let app = app.clone();
        async move {
            let (_, body) = send(app, "GET", &format!("/Episode/{item}/Segments"), "").await;
            json(&body)[0]["Id"].as_str().unwrap().to_owned()
        }
    };
    let (plural, shared) = (id_of(a).await, id_of(movie).await);
    // `b`'s segment published before ids were shared, under another id.
    let older = Uuid::from_u128(0xb0);
    seg.rows.lock().unwrap().push((
        ferrofin_traits::intro_skipper::provider_id(),
        MediaSegmentDto {
            id: older,
            item_id: b,
            type_: MediaSegmentType::Intro,
            start_ticks: 100_000_000,
            end_ticks: 600_000_000,
        },
    ));
    seg.failing.store(true, std::sync::atomic::Ordering::SeqCst);
    for (uri, item, want) in [
        (
            format!("/Episode/{a}/Segments/{plural}"),
            a,
            StatusCode::ACCEPTED,
        ),
        (
            format!("/MediaSegmentsApi/{shared}?itemId={movie}&type=Intro"),
            movie,
            StatusCode::ACCEPTED,
        ),
        (
            format!("/MediaSegmentsApi/{older}?itemId={b}&type=Intro"),
            b,
            StatusCode::ACCEPTED,
        ),
    ] {
        let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!(status, want, "{uri}: {body}");
        assert_eq!(json(&body)["Projection"], "Pending", "{uri}");
        let rows = app.intro_skipper.item_rows(item).await.unwrap();
        assert!(rows.segments.is_empty(), "{uri}: {rows:?}");
        assert_eq!(
            rows.tombstones.len(),
            usize::from(item != movie),
            "{uri}: {rows:?}"
        );
    }
}

/// A user's segment of `item`.
fn users(
    item: Uuid,
    mode: Mode,
    start: f64,
    end: f64,
) -> ferrofin_traits::intro_skipper::StoredSegment {
    ferrofin_traits::intro_skipper::StoredSegment {
        is_user_provided: true,
        source: ferrofin_model::intro_skipper::SegmentSource::User,
        ..stored(item, mode, start, end)
    }
}

/// Stores `segments` of `item` as they are, several of a mode too.
async fn seed(
    app: &AppState,
    item: Uuid,
    segments: Vec<ferrofin_traits::intro_skipper::StoredSegment>,
) {
    app.intro_skipper
        .change_segments(item, &move |_| {
            ferrofin_traits::intro_skipper::SegmentChange {
                insert: segments.clone(),
                ..Default::default()
            }
        })
        .await
        .unwrap();
}

/// Publishes a segment of `item` the plugin wrote under an id no row's id
/// names (an older id), as `provider` (the plugin's when `None`); its id.
fn publish_under(
    seg: &MemSegments,
    provider: Option<&str>,
    item: Uuid,
    type_: MediaSegmentType,
    (start_ticks, end_ticks): (i64, i64),
) -> Uuid {
    let id = Uuid::new_v4();
    seg.rows.lock().unwrap().push((
        provider.map_or_else(ferrofin_traits::intro_skipper::provider_id, str::to_owned),
        MediaSegmentDto {
            id,
            item_id: item,
            type_,
            start_ticks,
            end_ticks,
        },
    ));
    id
}

/// Every published row of `item`, whoever wrote it, as `(type, start, end)`.
fn all_published(seg: &MemSegments, item: Uuid) -> Vec<(MediaSegmentType, i64, i64)> {
    let mut rows: Vec<_> = seg
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, s)| s.item_id == item)
        .map(|(_, s)| (s.type_, s.start_ticks, s.end_ticks))
        .collect();
    rows.sort_by_key(|row| (row.1, row.2));
    rows
}

/// B17, gl-2160: 12.0's editor delete of an id that names nothing, neither a
/// segment of the item nor one published for it, answers `NotFound()` and
/// changes nothing (`ExternalSegmentNotFound`), whatever its type; the
/// stand-in deleted every segment of the mode. Another item's segment is
/// `NotFound()` too (`ExternalItemMismatch`), and stays.
#[tokio::test]
async fn an_editor_delete_of_nothing_answers_not_found_and_changes_nothing() {
    let (app, seg, _, _, [a, b], _) = with_season();
    seed(
        &app,
        a,
        vec![
            analysed(a, Mode::Introduction, 10.0, 60.0),
            users(a, Mode::Introduction, 100.0, 130.0),
            users(a, Mode::Commercial, 300.0, 330.0),
        ],
    )
    .await;
    seed(&app, b, vec![analysed(b, Mode::Introduction, 10.0, 60.0)]).await;
    app.intro_skipper
        .mark_analyzed(Mode::Introduction, &unversioned(&[a, b]), "h", "K")
        .await
        .unwrap();
    for item in [a, b] {
        ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), item)
            .await
            .unwrap();
    }
    let older = publish_under(
        &seg,
        None,
        b,
        MediaSegmentType::Intro,
        (100_000_000, 600_000_000),
    );
    let before = (
        app.intro_skipper.item_rows(a).await.unwrap(),
        all_published(&seg, a),
        all_published(&seg, b),
    );
    let missing = Uuid::from_u128(0x0f0f);
    for uri in [
        format!("/MediaSegmentsApi/{missing}?itemId={a}&type=Intro"),
        format!("/MediaSegmentsApi/{missing}?itemId={a}&type=Commercial"),
        format!("/MediaSegmentsApi/{missing}?itemId={a}&type=credits"),
        format!("/MediaSegmentsApi/{older}?itemId={a}&type=Intro"),
    ] {
        let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(json(&body)["title"], "Not Found", "{uri}");
        assert_eq!(
            (
                app.intro_skipper.item_rows(a).await.unwrap(),
                all_published(&seg, a),
                all_published(&seg, b),
            ),
            before,
            "{uri}"
        );
    }
    assert_eq!(
        recorded(app.intro_skipper.as_ref(), Mode::Introduction, &[a, b]).await,
        std::collections::HashSet::from([a, b])
    );
}

/// B17, gl-2160: `DeleteSegment_RejectsMismatchedOrUnsupportedExistingSegmentType_WithoutMutatingEitherStore`:
/// a published segment of another type than the requested one, a type
/// without a name too, is `400` with 12.0's message and changes neither the
/// segments, `MediaSegments` nor the analysis; so is another provider's.
#[rstest::rstest]
#[case::outro(None, MediaSegmentType::Outro, "Outro")]
#[case::unnamed(None, MediaSegmentType::Unrecognized(i32::MAX), "2147483647")]
#[case::another_providers(Some("Other"), MediaSegmentType::Recap, "Recap")]
#[tokio::test]
async fn an_editor_delete_of_another_type_is_refused(
    #[case] provider: Option<&str>,
    #[case] existing: MediaSegmentType,
    #[case] named: &str,
) {
    let (app, seg, _, _, [a, _], _) = with_season();
    for segment in [
        analysed(a, Mode::Introduction, 100.0, 160.0),
        analysed(a, Mode::Credits, 1200.0, 1260.0),
    ] {
        app.intro_skipper.update_timestamp(segment).await.unwrap();
    }
    for mode in [Mode::Introduction, Mode::Credits] {
        app.intro_skipper
            .mark_analyzed(mode, &unversioned(&[a]), "h", "K")
            .await
            .unwrap();
    }
    let id = publish_under(
        &seg,
        provider,
        a,
        existing,
        (12_000_000_000, 12_600_000_000),
    );
    let before = (
        app.intro_skipper.item_rows(a).await.unwrap(),
        all_published(&seg, a),
    );
    let (status, body) = send(
        app.clone(),
        "DELETE",
        &format!("/MediaSegmentsApi/{id}?itemId={a}&type=intro"),
        "",
    )
    .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            format!(
                r#""Segment \u0027{}\u0027 is {named}, not the requested type \u0027Intro\u0027.""#,
                id.hyphenated()
            )
        )
    );
    assert_eq!(
        (
            app.intro_skipper.item_rows(a).await.unwrap(),
            all_published(&seg, a),
        ),
        before
    );
    for mode in [Mode::Introduction, Mode::Credits] {
        assert_eq!(
            recorded(app.intro_skipper.as_ref(), mode, &[a]).await,
            std::collections::HashSet::from([a]),
            "{mode:?}"
        );
    }
}

/// B17, gl-2160: the plugin's published segment under an older id takes its
/// segment with it by 12.0's `FindUncorrelatedCounterpart`: the one within a
/// tick of each bound (`EditorDelete_Uncorrelated_MatchesWithinOneTick`),
/// else the mode's only one (`ModeWideFallback_HealsDrift`), an analysed one
/// kept as a tombstone; not one of two
/// (`DeleteSegment_DriftedRow_KeepsExactMatching_WhenModeHasMultipleActiveRows`)
/// and never a Commercial (`DeleteSegment_DriftedCommercialRow_KeepsExactMatching`).
/// The published segment goes either way, and the item is published.
#[rstest::rstest]
#[case::within_one_tick(vec![(Mode::Introduction, 0.123_839_8, 50.0, true)],
    MediaSegmentType::Intro, (1_238_397, 500_000_000), vec![], vec![])]
#[case::the_modes_only_one(vec![(Mode::Introduction, 50.0, 60.0, false)],
    MediaSegmentType::Intro, (100_000_000, 200_000_000), vec![], vec![(Mode::Introduction, 50.0)])]
#[case::not_one_of_two(
    vec![(Mode::Introduction, 10.0, 60.0, true), (Mode::Introduction, 100.0, 160.0, true)],
    MediaSegmentType::Intro, (2_000_000_000, 2_600_000_000),
    vec![(MediaSegmentType::Intro, 100_000_000), (MediaSegmentType::Intro, 1_000_000_000)], vec![])]
#[case::never_a_commercial(vec![(Mode::Commercial, 10.0, 20.0, true)],
    MediaSegmentType::Commercial, (300_000_000, 400_000_000),
    vec![(MediaSegmentType::Commercial, 100_000_000)], vec![])]
#[tokio::test]
async fn an_older_published_segment_takes_its_counterpart(
    #[case] segments: Vec<(Mode, f64, f64, bool)>,
    #[case] type_: MediaSegmentType,
    #[case] bounds: (i64, i64),
    #[case] kept: Vec<(MediaSegmentType, i64)>,
    #[case] tombstones: Vec<(Mode, f64)>,
) {
    let (app, seg, _, _, [item, _], _) = with_episodes([Uuid::new_v4(), Uuid::new_v4()]);
    let segments = segments
        .into_iter()
        .map(|(mode, start, end, user)| {
            if user {
                users(item, mode, start, end)
            } else {
                analysed(item, mode, start, end)
            }
        })
        .collect();
    seed(&app, item, segments).await;
    let older = publish_under(&seg, None, item, type_, bounds);
    let name = serde_json::to_value(type_).unwrap();
    let (status, body) = send(
        app.clone(),
        "DELETE",
        &format!(
            "/MediaSegmentsApi/{older}?itemId={item}&type={}",
            name.as_str().unwrap()
        ),
        "",
    )
    .await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
    assert_eq!(published(&seg, item), kept);
    assert!(published_ids(&seg, item).iter().all(|row| row.2 != older));
    let rows = app.intro_skipper.item_rows(item).await.unwrap();
    assert_eq!(rows.segments.len(), kept.len(), "{rows:?}");
    let gone: Vec<_> = rows.tombstones.iter().map(|t| (t.mode, t.start)).collect();
    assert_eq!(gone, tombstones);
}

/// B17, gl-2160: with `UpdateMediaSegments` off, the editor delete answers
/// `202` `Skipped` with the deleted segment and leaves `MediaSegments` as it
/// was; the next publish of the item drops the published segment. Deleting
/// it again meanwhile answers `200` and takes no other segment
/// (`RetriedDelete_IsIgnored_AndClaimsNoFurtherSegment`, measured on 12.0.8:
/// `202`, then `200`), by the id the plugin shares and by an older id.
#[rstest::rstest]
#[case::shared_id(false)]
#[case::older_id(true)]
#[tokio::test]
async fn an_editor_delete_waits_for_publishing(#[case] older: bool) {
    let (app, seg, series, season, [a, b], movie) = with_episodes([Uuid::new_v4(), Uuid::new_v4()]);
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    seed(
        &app,
        a,
        vec![
            users(a, Mode::Introduction, 12.0, 34.0),
            users(a, Mode::Introduction, 52.0, 61.0),
        ],
    )
    .await;
    ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), a)
        .await
        .unwrap();
    let id = if older {
        // Published again under an older id, as before ids were shared.
        let mut rows = seg.rows.lock().unwrap();
        let row = rows
            .iter_mut()
            .find(|(_, s)| s.start_ticks == 120_000_000)
            .unwrap();
        row.1.id = Uuid::new_v4();
        row.1.id
    } else {
        published_ids(&seg, a)[0].2
    };
    let all = all_published(&seg, a);
    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let uri = format!("/MediaSegmentsApi/{id}?itemId={a}&type=Intro");
    let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let accepted = json(&body);
    assert_eq!(
        (&accepted["ChangeStatus"], &accepted["Projection"]),
        (&"Accepted".into(), &"Skipped".into())
    );
    assert_eq!(accepted["Segments"][0]["Start"], 12.0);
    assert_eq!(accepted["Segments"][0]["Source"], "User");
    assert_eq!(all_published(&seg, a), all);
    for _ in 0..2 {
        let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
        assert_eq!(all_published(&seg, a), all);
        assert_eq!(
            tier(&app, a).await,
            [("Introduction".to_owned(), 52.0, 61.0, "User".to_owned())]
        );
    }
    analysis
        .publish_off
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (status, _) = post_editor_segment(
        &app,
        a,
        r#"{"Type":"Recap","StartTicks":0,"EndTicks":50000000}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        all_published(&seg, a),
        [
            (MediaSegmentType::Recap, 0, 50_000_000),
            (MediaSegmentType::Intro, 520_000_000, 610_000_000),
        ]
    );
    // Published, the segment is gone: deleting it again is `NotFound()`.
    let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(tier(&app, a).await.len(), 2);
}

/// 12.0's `[FromBody] TimeStamps timestamps` is non-nullable, so a JSON
/// `null` body fails to bind before the action runs and its
/// `timestamps == null` arm never answers: `400`, as measured on Intro
/// Skipper 12.0.2.0 under Jellyfin 12.4.
#[tokio::test]
async fn a_null_timestamps_body_is_refused_before_the_action() {
    let (app, _, _, _, [a, _], _) = with_season();
    let (status, body) = send(app, "POST", &format!("/Episode/{a}/Timestamps"), "null").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json(&body)["errors"],
        serde_json::json!({
            "": ["A non-empty request body is required."],
            "timestamps": ["The timestamps field is required."],
        })
    );
}

/// The editor delete of another provider's segment that the immediate publish
/// did not apply: `UpdateMediaSegments` off, or the publish failing.
#[derive(Debug, Clone, Copy)]
enum Unapplied {
    Skipped,
    Pending,
}

/// B17, gl-2164: 12.0 journals the editor delete of another provider's
/// published segment (`EditorDelete_ForeignRow_…`, `DeleteExternalRowAsync`)
/// and answers as every change does (`SegmentChangeHttp.Map`): `202 Skipped`
/// while publishing is off (`DisabledProjection_IsSkippedThenAppliedOnEnable`),
/// `202 Pending` when the publish fails (`FailedApply_RetainsJournaledOperation`),
/// the segment published meanwhile. A repeat answers `200` and takes nothing
/// (`RetriedDelete_IsIgnored_AndClaimsNoFurtherSegment`); the next publish of
/// the item deletes it (`SkippedExternalOperations_ReplayInOrderOnEnable`,
/// `ProjectionFailure_…_AndManualRetryConverges`), and a delete after that
/// is `NotFound()`. Before, the segment went at once (or `500` on a failure).
#[rstest::rstest]
#[case::publishing_off(Unapplied::Skipped)]
#[case::publish_failing(Unapplied::Pending)]
#[tokio::test]
async fn an_editor_delete_of_another_providers_segment_waits_for_publishing(
    #[case] unapplied: Unapplied,
) {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    seed(&app, a, vec![users(a, Mode::Introduction, 52.0, 61.0)]).await;
    ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), a)
        .await
        .unwrap();
    let other = publish_under(
        &seg,
        Some("Other"),
        a,
        MediaSegmentType::Intro,
        (100_000_000, 300_000_000),
    );
    let all = all_published(&seg, a);
    match unapplied {
        Unapplied::Skipped => analysis
            .publish_off
            .store(true, std::sync::atomic::Ordering::SeqCst),
        Unapplied::Pending => seg.failing.store(true, std::sync::atomic::Ordering::SeqCst),
    }
    let uri = format!("/MediaSegmentsApi/{other}?itemId={a}&type=Intro");
    let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let projection = match unapplied {
        Unapplied::Skipped => "Skipped",
        Unapplied::Pending => "Pending",
    };
    assert_eq!(
        json(&body),
        serde_json::json!({"ChangeStatus": "Accepted", "Projection": projection, "Segments": []})
    );
    assert_eq!(all_published(&seg, a), all);
    for _ in 0..2 {
        let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
        assert_eq!(all_published(&seg, a), all);
        assert_eq!(
            tier(&app, a).await,
            [("Introduction".to_owned(), 52.0, 61.0, "User".to_owned())]
        );
    }
    let work = app.intro_skipper.projection_work(a).await.unwrap().unwrap();
    assert_eq!(work.deletes.len(), 1, "{work:?}");
    assert_eq!(work.attempts > 0, matches!(unapplied, Unapplied::Pending));
    analysis
        .publish_off
        .store(false, std::sync::atomic::Ordering::SeqCst);
    seg.failing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // What the projection worker does with the journaled item.
    assert!(
        ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), a)
            .await
            .unwrap()
    );
    assert_eq!(
        all_published(&seg, a),
        [(MediaSegmentType::Intro, 520_000_000, 610_000_000)]
    );
    assert_eq!(app.intro_skipper.projection_work(a).await.unwrap(), None);
    let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 12.0's `EditorDelete_RetryAfterJournaledDeleteEmptiedJellyfin_IsIgnoredNotRejected`:
/// a publish that applied the journaled delete and then failed leaves the
/// delete journaled; deleting the segment again, gone from `MediaSegments`,
/// answers by that delete, not `NotFound()`, and the next publish retires it.
#[tokio::test]
async fn a_repeat_after_the_journaled_delete_applied_is_answered_by_it() {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    let other = publish_under(
        &seg,
        Some("Other"),
        a,
        MediaSegmentType::Outro,
        (100_000_000, 300_000_000),
    );
    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let uri = format!("/MediaSegmentsApi/{other}?itemId={a}&type=Outro");
    let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // The publish's delete runs; its replace of the plugin's rows fails.
    seg.rows.lock().unwrap().retain(|(_, s)| s.id != other);
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/MediaSegmentsApi/{other}?itemId={a}&type=Intro"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another type is no repeat");
    let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
    analysis
        .publish_off
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (status, body) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
    assert_eq!(app.intro_skipper.projection_work(a).await.unwrap(), None);
    let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 12.0's `NoReprojectProbe_DoesNotForceRunPendingWork` and
/// `DeleteAndRestoreOfUnknownId_JournalNothing`: a change naming nothing
/// journals nothing and publishes nothing, so a failed item keeps its
/// backoff; an editor delete of nothing is `NotFound()` the same way.
#[tokio::test]
async fn a_change_naming_nothing_journals_nothing() {
    let (app, seg, _, _, [a, _], _) = with_season();
    let unknown = Uuid::from_u128(0x99);
    for (method, uri) in [
        ("DELETE", format!("/Episode/{a}/Segments/{unknown}")),
        ("POST", format!("/Episode/{a}/Segments/{unknown}/Restore")),
        (
            "DELETE",
            format!("/MediaSegmentsApi/{unknown}?itemId={a}&type=Intro"),
        ),
    ] {
        let (status, _) = send(app.clone(), method, &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        assert_eq!(app.intro_skipper.projection_work(a).await.unwrap(), None);
    }
    assert!(seg.rows.lock().unwrap().is_empty());
}

/// 12.0's `Apply_DropsRewrittenRowOperationWithoutDeleting`: a journaled
/// delete takes the segment under its id only while it still has the type
/// and bounds it was decided on; one rewritten since stays, and the delete
/// counts as done, so the item is published.
#[rstest::rstest]
#[case::another_type(MediaSegmentType::Outro, 100_000_000, 300_000_000)]
#[case::another_start(MediaSegmentType::Intro, 100_000_001, 300_000_000)]
#[case::another_end(MediaSegmentType::Intro, 100_000_000, 300_000_001)]
#[tokio::test]
async fn a_journaled_delete_takes_only_the_segment_it_was_decided_on(
    #[case] type_: MediaSegmentType,
    #[case] start: i64,
    #[case] end: i64,
) {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    let other = publish_under(
        &seg,
        Some("Other"),
        a,
        MediaSegmentType::Intro,
        (100_000_000, 300_000_000),
    );
    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let uri = format!("/MediaSegmentsApi/{other}?itemId={a}&type=Intro");
    let (status, _) = send(app.clone(), "DELETE", &uri, "").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    {
        let mut rows = seg.rows.lock().unwrap();
        let row = &mut rows.iter_mut().find(|(_, s)| s.id == other).unwrap().1;
        (row.type_, row.start_ticks, row.end_ticks) = (type_, start, end);
    }
    assert!(
        ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), a)
            .await
            .unwrap()
    );
    assert_eq!(all_published(&seg, a), [(type_, start, end)]);
    assert_eq!(app.intro_skipper.projection_work(a).await.unwrap(), None);
}

/// 12.0's `CoalescedWork_AppliesLatestTruthOnce` and
/// `DisabledMirror_IsSkippedWithoutArmingBackoff`: changes made while
/// publishing is off wait, journaled without a failure, and one publish
/// brings the item to what it serves then, retiring them all.
#[tokio::test]
async fn changes_made_while_publishing_is_off_are_published_at_once_later() {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for body in [
        r#"{"Type":"Recap","StartTicks":0,"EndTicks":50000000}"#,
        r#"{"Type":"Intro","StartTicks":100000000,"EndTicks":200000000}"#,
    ] {
        let (status, _) = post_editor_segment(&app, a, body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let work = app.intro_skipper.projection_work(a).await.unwrap().unwrap();
    assert_eq!(
        (work.version, work.attempts, work.next_attempt),
        (2, 0, None)
    );
    assert_eq!(all_published(&seg, a), Vec::new());
    analysis
        .publish_off
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(app.intro_skipper.projection_items(None).await.unwrap(), [a]);
    assert!(
        ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), a)
            .await
            .unwrap()
    );
    assert_eq!(
        all_published(&seg, a),
        [
            (MediaSegmentType::Recap, 0, 50_000_000),
            (MediaSegmentType::Intro, 100_000_000, 200_000_000),
        ]
    );
    assert_eq!(
        app.intro_skipper.projection_items(None).await.unwrap(),
        Vec::<Uuid>::new()
    );
}

/// Owner decision of 2026-12-18 (gl-2164): a user's erase journals every
/// item it addresses, as 12.0's `EraseItemsAsync` does, rows deleted or not.
/// A season erased while `UpdateMediaSegments` is off leaves an episode
/// without a segment, whose published row of the plugin's is stale, behind
/// until publishing is on; then the projection worker's publish removes it,
/// and the other episode's automatic segment goes with its row.
#[tokio::test]
async fn a_season_erased_while_publishing_is_off_is_published_when_it_is_on() {
    let (app, seg, series, season, [a, b], movie) = with_season();
    let analysis = Arc::new(FakeAnalysis::of_season(series, season, [a, b], movie));
    let app = app.with_intro_skipper_analysis(Arc::clone(&analysis) as _);
    // `a`: no segment, a stale published row; `b`: an analysed intro, published.
    publish_under(&seg, None, a, MediaSegmentType::Intro, (0, 300_000_000));
    seed(&app, b, vec![stored(b, Mode::Introduction, 10.0, 40.0)]).await;
    ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), b)
        .await
        .unwrap();
    analysis
        .publish_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, _) = send(
        app.clone(),
        "DELETE",
        &format!("/Intros/Show/{series}/{season}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        all_published(&seg, a),
        [(MediaSegmentType::Intro, 0, 300_000_000)]
    );
    assert_eq!(all_published(&seg, b).len(), 1);
    let mut journaled = vec![a, b];
    journaled.sort_unstable();
    assert_eq!(
        app.intro_skipper.projection_items(None).await.unwrap(),
        journaled
    );
    analysis
        .publish_off
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // What the projection worker does with each journaled item.
    for item in app.intro_skipper.projection_items(None).await.unwrap() {
        assert!(
            ferrofin_traits::intro_skipper::refresh(app.intro_skipper.as_ref(), seg.as_ref(), item)
                .await
                .unwrap()
        );
    }
    assert_eq!(all_published(&seg, a), Vec::new());
    assert_eq!(all_published(&seg, b), Vec::new());
    assert_eq!(
        app.intro_skipper.projection_items(None).await.unwrap(),
        Vec::<Uuid>::new()
    );
}
