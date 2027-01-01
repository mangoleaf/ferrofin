//! The statements a request runs, end to end.
//!
//! Each test boots the real composition root over a temp data dir with a
//! scanned movies library (and the playlists folder every server provisions),
//! and records, through a global subscriber, the `sqlx::query` events emitted
//! inside one request's span (the SQLite worker enters the caller's span).
//!
//! - `GET /Users/{id}/Views` (gl-981). The home screen's view row asks three
//!   questions about the libraries' physical folders: the scope of 12.2's
//!   `HasVisibleItem` probe for the playlists folder, that probe's own query,
//!   and the views' `ChildCount` (`GetChildCountSourceIds`). All three read
//!   `CollectionFolder` rows, which the library set the visibility check caches
//!   already holds, `Data` included. The probe's scope also looks for the Live
//!   TV view among the `UserView` rows it has just read. So a warm request reads
//!   neither again. Then, the set still warm, it toggles the library's
//!   `Enabled` option through the dashboard's endpoint and checks the user's
//!   scope follows on the next request.
//! - A library browse whose page holds a movie with versions (gl-1083). Its
//!   version resume (`GetResumeUserDataBatch`) takes the page's own items' user
//!   data from the page, as upstream's cache answers them, and reads only what
//!   the user stored on the versions off the page: none here, so no user-data
//!   key is derived.
//! - `GET /Users/{id}/Views` on a server holding the Live TV view (gl-1154).
//!   The Live TV gate (`IsLiveTvEnabled`: the user's permission, and whether a
//!   tuner is configured) is asked three times by one views request, and
//!   upstream answers it from the `LiveTvOptions` it holds in memory. So the
//!   tuner hosts are read once after a write to them, and not again while
//!   that answer is cached; a tuner added or removed through the API reaches
//!   the very next request.
//! - `GET /Items?parentId=` on a library and on a box set (gl-1153). The
//!   handler's parent visibility check reads the parent's row, and the query
//!   carries it, so the repository's scope resolution, the folder listing
//!   and the box set's display order work from it: the parent's row is read
//!   once, as upstream's controller reads it once (`GetParentItem`).
//! - `POST /Sessions/Playing`, then `GET /Sessions` twice (gl-1242). The start
//!   report builds no `NowPlayingItem`: the first listing builds it, from the
//!   row the report read, and the second copies it.
//! - `POST /Sessions/Playing` and `/Sessions/Playing/Stopped` (gl-1392). Each
//!   reads the item's row once: the playback activity entry is written from
//!   the event's `MediaInfo`, as upstream's `PlaybackStartLogger` and
//!   `PlaybackStopLogger` read `eventArgs.MediaInfo` and query nothing.
//! - `GET /Sessions`, plain and with `controllableByUserId`, from an
//!   administrator and from a user (gl-1265). The permissions the listing
//!   checks come from the policy cache, as upstream reads them from the user
//!   it holds, and the caller's row is read once; a policy saved through the
//!   API reaches the very next listing.
//! - The user's views with the Live TV view and the user's playlists view
//!   (gl-1322). Both rows are in the listing of view rows the read takes, so a
//!   warm read looks neither up by id; a row deleted since is made again.
//! - `GET /Items?Fields=ProviderIds`, `GET /Items/{id}`,
//!   `GET /Items?Fields=ExternalUrls` and the similar-items routes of a movie
//!   as a user (gl-1323, gl-2075). The DTO's provider ids and the key of the
//!   user data the user never wrote come from the page's `BaseItemProviders`
//!   rows, read once, as upstream's both come from the item's `Provider`
//!   navigation.
//! - `POST /Items/{id}/PlaybackInfo` on a movie in two versions (gl-1317).
//!   The group's streams and attachments are read in one statement each, the
//!   user's remembered tracks once for the item, not once per source, and the
//!   forced-probe check works from the row the handler read.
//! - A series' episodes and seasons with `ExternalUrls` (gl-1390): with and
//!   without user data, with `ProviderIds`, an episode's own page, and a page
//!   listing the series too, in both orders. The links come from the series'
//!   provider ids as well as the items' own, and both are read in one
//!   `BaseItemProviders` query.
//! - An unscoped `GET /Items?Recursive=true` (gl-1283). Its scope, the user's
//!   libraries, views and playlists folder, comes from the cached library set,
//!   as upstream holds them in memory: a warm listing reads none of those rows.
//!   With no set live, as after its TTL, a listing reads the set and caches it,
//!   so the next listing reads none of them either (gl-1399).
//! - `GET /Playlists/{id}/Items` and `GET /Playlists/{id}` on a playlist naming
//!   a movie twice (gl-1492). The listing's standalone visibility check runs
//!   over the member rows the listing read, as upstream's `IsVisible` runs
//!   over the `GetManageableItems()` it holds, so no member row is read again
//!   by id; the playlist's `ItemIds` come from its links, with no member row.
//! - A movie page with `People`, as users with and without parental limits
//!   (gl-2182). Only a blocked tag or a rating limit can hide a person
//!   (`Person.IsVisible`), so for a user with neither, asking for `People`
//!   reads no person's row; with either, the rows are read and the person
//!   carrying the tag or the rating leaves the credits.
//! - Item pages and list pages, for the administrator, a user with a blocked
//!   tag and an API key (gl-2331): how many statements each page runs. Many of
//!   them at once, on a pool of one or two readers, answer as each does alone.
//! - A plugin's `query-items` for 1,000 films and `item-details` for 100
//!   (gl-2373) run the statements of one film: the watch state, provider ids,
//!   credits, versions and streams of a page are read in batches of 256. What
//!   it reads for a user is also compared with what `GET /Items` answers them.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::{ChapterEntity, MediaStreamInfoEntity};
use ferrofin_db::sql;
use ferrofin_model::entities::MediaStreamType;
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use ferrofin_traits::library::ScanTrigger;
use ferrofin_traits::persistence::{ChapterRepository as _, MediaStreamRepository as _};
use tower::ServiceExt as _;
use tracing::Instrument as _;
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "request-statements-pw";

/// The span the recorded views request runs in.
const VIEWS_SPAN: &str = "gl981_views_request";

/// The span the recorded browse with a version group runs in.
const VERSIONS_SPAN: &str = "gl1083_version_resume_request";

/// The span the recorded views requests around a tuner's writes run in.
const LIVE_TV_SPAN: &str = "gl1154_live_tv_views_request";

/// The span the recorded browses of a parent run in.
const PARENT_SPAN: &str = "gl1153_parent_browse_request";

/// The span the recorded playback start reports run in.
const PLAYING_SPAN: &str = "gl1242_playing_request";

/// The span the recorded session listings run in.
const SESSIONS_SPAN: &str = "gl1265_sessions_request";

/// The span the recorded views reads holding the Live TV and playlists views
/// run in.
const VIEW_ROWS_SPAN: &str = "gl1322_view_rows_read";

/// The span the recorded item reads with provider ids run in.
const PROVIDERS_SPAN: &str = "gl1323_provider_ids_request";
/// The span the recorded playback info request runs in.
const PLAYBACK_INFO_SPAN: &str = "gl1317_playback_info_request";

/// The span the recorded episode listings with links run in.
const SERIES_PROVIDERS_SPAN: &str = "gl1390_series_provider_ids_request";

/// The span the recorded unscoped listing runs in.
const UNSCOPED_SPAN: &str = "gl1283_unscoped_listing_request";

/// The span the recorded playlist reads run in.
const PLAYLIST_SPAN: &str = "gl1492_playlist_read";

/// The span the recorded pages with and without credits run in.
const PEOPLE_SPAN: &str = "gl2182_people_request";

/// The span the recorded pages with many fields run in.
const PAGE_SPAN: &str = "gl2331_page_request";

/// The span the recorded item reads of a plugin run in.
const PLUGIN_SPAN: &str = "gl2373_plugin_item_read";

/// The span the recorded pages with hidden details run in.
const HIDDEN_SPAN: &str = "gl2385_hidden_details_request";

/// The statements recorded inside each test's span, in order, tagged with the
/// span: `cargo test` runs a binary's tests on threads of one process.
static STATEMENTS: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

/// Records the text of every `sqlx::query` event emitted inside one of the
/// recorded spans.
struct Statements;

impl<S> tracing_subscriber::Layer<S> for Statements
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let Some(span) = ctx.event_scope(event).and_then(|mut scope| {
            scope.find_map(|span| {
                [
                    VIEWS_SPAN,
                    VERSIONS_SPAN,
                    LIVE_TV_SPAN,
                    PARENT_SPAN,
                    PLAYING_SPAN,
                    SESSIONS_SPAN,
                    VIEW_ROWS_SPAN,
                    PROVIDERS_SPAN,
                    PLAYBACK_INFO_SPAN,
                    SERIES_PROVIDERS_SPAN,
                    UNSCOPED_SPAN,
                    PLAYLIST_SPAN,
                    PEOPLE_SPAN,
                    PAGE_SPAN,
                    PLUGIN_SPAN,
                    HIDDEN_SPAN,
                ]
                .into_iter()
                .find(|name| span.name() == *name)
            })
        }) else {
            return;
        };
        let mut text = StatementText(String::new());
        event.record(&mut text);
        STATEMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                span,
                text.0.split_whitespace().collect::<Vec<_>>().join(" "),
            ));
    }
}

/// Forgets what was recorded inside `span`.
fn clear_statements(span: &str) {
    STATEMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(recorded, _)| *recorded != span);
}

/// The statements recorded inside `span`, in order, without those that open a
/// connection: a read that finds every open one in use may open another.
fn statements_in(span: &str) -> Vec<String> {
    STATEMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(recorded, statement)| {
            *recorded == span && !statement.contains("PRAGMA journal_mode")
        })
        .map(|(_, statement)| statement.clone())
        .collect()
}

/// sqlx's `summary` (the statement's start) and `db.statement` (the whole
/// statement, when the summary is cut short).
struct StatementText(String);

impl tracing::field::Visit for StatementText {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if matches!(field.name(), "summary" | "db.statement") {
            self.0.push_str(value);
            self.0.push(' ');
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if matches!(field.name(), "summary" | "db.statement") {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{value:?} ");
        }
    }
}

/// A booted server plus what the test drives it with.
struct Harness {
    wired: WiredApp,
    /// The server's database, whose cached library set the test checks.
    db: Database,
    /// The movies library's media directory.
    movies_dir: String,
    _temp: tempfile::TempDir,
}

/// Boots the composition root over a temp DB and seeds the admin, with a
/// movies directory holding `files` (paths under it).
async fn boot(files: &[&str]) -> Harness {
    boot_with_readers(files, None).await
}

/// [`boot`] with a reader pool of `readers` connections (`FERROFIN_DB_POOL`).
async fn boot_with_readers(files: &[&str], readers: Option<u32>) -> Harness {
    let temp = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir_all(temp.path().join("config")).expect("config dir");
    let config = Config {
        server_name: "ferrofin-request-statements".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        // The longest allowed: at the default 30 seconds, a slow run's caches
        // can lapse between a warm read and the recorded one after it.
        auth_cache_ttl_secs: Some(300),
        row_cache_ttl_secs: Some(300),
        ..Config::test_stub(temp.path())
    };
    let movies_dir = temp.path().join("movies");
    for file in files {
        let path = movies_dir.join(file);
        std::fs::create_dir_all(path.parent().expect("movie dir")).expect("movie dir");
        std::fs::write(path, [0u8; 1024]).expect("movie file");
    }
    std::fs::create_dir_all(&config.data_dir).expect("data dir");
    let db = Database::connect_sized(&config.database_url(), readers)
        .await
        .expect("open db");
    db.run_migrations().await.expect("migrations");
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state");
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .expect("seed admin");
    Harness {
        wired,
        db,
        movies_dir: movies_dir.to_string_lossy().into_owned(),
        _temp: temp,
    }
}

/// Sends `method uri` with `auth_header` and an optional JSON body; returns
/// status + JSON body.
async fn send(
    router: &axum::Router,
    auth_header: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, auth_header);
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("valid JSON body")
    };
    (status, json)
}

/// Percent-encodes a path for a query string, keeping `/`.
fn urlencoding(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Installs [`Statements`] as the process's subscriber, once.
fn record_statements() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Statements))
            .expect("no other subscriber in this binary");
    });
}

/// Signs `user` in from `device_id`; returns the authorization header and the
/// user's id.
async fn sign_in(
    router: &axum::Router,
    user: &str,
    password: &str,
    device_id: &str,
) -> (String, String) {
    let client = format!(
        r#"MediaBrowser Client="Request Statements", Device="Test Rig", DeviceId="{device_id}", Version="1.0.0""#
    );
    let (status, auth) = send(
        router,
        &client,
        "POST",
        "/Users/AuthenticateByName",
        Some(serde_json::json!({ "Username": user, "Pw": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{user} authenticates: {auth}");
    let token = auth["AccessToken"].as_str().expect("token");
    let user_id = auth["User"]["Id"].as_str().expect("user id").to_owned();
    (format!(r#"{client}, Token="{token}""#), user_id)
}

/// Signs the admin in, adds the movies library with no remote fetchers and
/// scans it; returns the admin's authorization header and user id.
async fn sign_in_and_scan(harness: &Harness, router: &axum::Router) -> (String, String) {
    let (auth_header, user_id) = sign_in(router, ADMIN_USER, ADMIN_PASSWORD, "rig-rs").await;

    // No remote metadata or image fetchers: a scan that asks TMDb waits on it.
    let (status, body) = send(
        router,
        &auth_header,
        "POST",
        &format!(
            "/Library/VirtualFolders?name=Movies&collectionType=movies&paths={}&refreshLibrary=false",
            urlencoding(&harness.movies_dir)
        ),
        Some(serde_json::json!({"LibraryOptions": {"TypeOptions": [
            {"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}
        ]}})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "library added: {body}");
    // Awaited, not queued: the end of a scan writes the library row, which
    // drops the cached library set the recorded request is meant to find.
    assert!(
        harness
            .wired
            .state
            .library
            .run_library_scan(ScanTrigger::Api, None)
            .await
            .expect("scan"),
        "the scan ran"
    );
    (auth_header, user_id)
}

/// Adds a shows library holding one episode of a series named with its Tmdb
/// and Tvdb ids, with no remote fetchers, and scans it; returns the series' id.
async fn scan_a_show(
    harness: &Harness,
    router: &axum::Router,
    auth_header: &str,
    user_id: &str,
) -> String {
    let shows = std::path::Path::new(&harness.movies_dir).with_file_name("shows");
    let episode = shows.join("Show (2008) [tmdbid-1396] [tvdbid-81189]/Season 01/Show S01E01.mkv");
    std::fs::create_dir_all(episode.parent().expect("season dir")).expect("season dir");
    std::fs::write(&episode, [0u8; 1024]).expect("episode file");
    let (status, body) = send(
        router,
        auth_header,
        "POST",
        &format!(
            "/Library/VirtualFolders?name=Shows&collectionType=tvshows&paths={}&refreshLibrary=false",
            urlencoding(&shows.to_string_lossy())
        ),
        Some(serde_json::json!({"LibraryOptions": {"TypeOptions": [
            {"Type": "Series", "MetadataFetchers": [], "ImageFetchers": []},
            {"Type": "Season", "MetadataFetchers": [], "ImageFetchers": []},
            {"Type": "Episode", "MetadataFetchers": [], "ImageFetchers": []}
        ]}})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "library added: {body}");
    assert!(
        harness
            .wired
            .state
            .library
            .run_library_scan(ScanTrigger::Api, None)
            .await
            .expect("scan"),
        "the scan ran"
    );
    let (status, series) = send(
        router,
        auth_header,
        "GET",
        &format!("/Items?userId={user_id}&includeItemTypes=Series&recursive=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "series: {series}");
    series["Items"][0]["Id"]
        .as_str()
        .expect("the series")
        .to_owned()
}

#[tokio::test]
async fn a_warm_views_request_reads_no_library_row_again() {
    record_statements();
    let harness = boot(&[
        "Film Alpha (1999)/Film Alpha (1999).mkv",
        "Film Beta (2004)/Film Beta (2004).mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let views_uri = format!("/Users/{user_id}/Views");
    let movies_count = |views: &serde_json::Value| {
        views["Items"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["Name"] == "Movies")
                .and_then(|item| item["ChildCount"].as_i64())
        })
    };

    // Warm: the visibility check has cached the library set.
    let (status, warm) = send(&router, &auth_header, "GET", &views_uri, None).await;
    assert_eq!(status, StatusCode::OK, "views: {warm}");
    assert!(
        harness.db.cached_libraries().is_some(),
        "a views request leaves the library set cached"
    );
    clear_statements(VIEWS_SPAN);
    let (status, views) = send(&router, &auth_header, "GET", &views_uri, None)
        .instrument(tracing::info_span!(VIEWS_SPAN))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(views, warm, "the recorded request answers as the warm one");
    assert_eq!(movies_count(&views), Some(2), "{views}");
    let statements = statements_in(VIEWS_SPAN);
    let listing = statements.join("\n");
    // The recording sees the request: its child count is there.
    assert!(
        statements
            .iter()
            .any(|s| s.contains(r#"SELECT bi."ParentId", COUNT(*)"#)),
        "the views' child count is recorded:\n{listing}"
    );
    assert!(
        !statements
            .iter()
            .any(|s| s.contains(r#"WHERE "Data" IS NOT NULL AND +"Type" ="#)),
        "the libraries' physical folders come from the cached library set:\n{listing}"
    );
    assert!(
        !statements
            .iter()
            .any(|s| s.contains(r#"WHERE "Type" = ?1 AND ("Path" LIKE"#)),
        "the Live TV view is found among the rows the scope read:\n{listing}"
    );
    assert!(
        harness.db.cached_libraries().is_some(),
        "the set stayed cached through the recorded request"
    );

    a_dashboard_toggle_reaches_the_next_request(&harness, &router, &auth_header, &user_id).await;
}

/// An unscoped `GET /Items?Recursive=true&IncludeItemTypes=Movie` (gl-1283):
/// `AddUserToQuery` scopes it to the user's views, the libraries, the
/// playlists folder and the `UserView` rows, which upstream holds in memory.
/// The cached library set holds all of them, so a warm listing reads none of
/// their rows again. With none live, as after its TTL, a listing reads the set
/// and caches it, so the next one reads none either (gl-1399).
#[tokio::test]
async fn a_warm_unscoped_listing_reads_no_library_or_view_row_again() {
    record_statements();
    let harness = boot(&[
        "Film Alpha (1999)/Film Alpha (1999).mkv",
        "Film Beta (2004)/Film Beta (2004).mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let uri = format!("/Items?Recursive=true&IncludeItemTypes=Movie&userId={user_id}");

    let (status, warm) = send(&router, &auth_header, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "listing: {warm}");
    assert_eq!(warm["TotalRecordCount"], 2, "{warm}");
    assert!(
        harness.db.cached_libraries().is_some(),
        "a listing leaves the library set cached"
    );
    a_listing_reading_no_library_or_view_row(&router, &auth_header, &uri, &warm).await;

    // The set gone, as when its TTL lapses (gl-1399): a listing reads the
    // rows and caches them, so the next one reads none.
    harness.db.invalidate_libraries();
    let (status, cold) = send(&router, &auth_header, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cold, warm, "the cold listing answers as the warm one");
    assert!(
        harness.db.cached_libraries().is_some(),
        "a cold listing caches the library set"
    );
    a_listing_reading_no_library_or_view_row(&router, &auth_header, &uri, &warm).await;
}

/// Sends `uri` inside [`UNSCOPED_SPAN`] and checks it answers `warm` and reads
/// none of the scope's library, view or playlists-folder rows.
async fn a_listing_reading_no_library_or_view_row(
    router: &axum::Router,
    auth_header: &str,
    uri: &str,
    warm: &serde_json::Value,
) {
    clear_statements(UNSCOPED_SPAN);
    let (status, page) = send(router, auth_header, "GET", uri, None)
        .instrument(tracing::info_span!(UNSCOPED_SPAN))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&page, warm, "the recorded request answers as the warm one");
    let statements = statements_in(UNSCOPED_SPAN);
    let listing = statements.join("\n");
    assert!(
        statements
            .iter()
            .any(|s| s.contains(r#"bi."TopParentId" IN ("#)),
        "the scoped listing is recorded:\n{listing}"
    );
    assert!(
        !statements
            .iter()
            .any(|s| s.contains(r#"FROM "BaseItems" WHERE "Type" IN ("#)
                || s.contains(r#"WHERE "Data" IS NOT NULL AND +"Type" ="#)),
        "the scope's libraries, views and playlists folder come from the cached \
         library set:\n{listing}"
    );
}

/// A movie with two versions on a library browse, the runtime-sorted edge
/// request of the release gate: the page's version resume
/// (`GetResumeUserDataBatch`, `DtoService.cs:171-180`) takes the primary's
/// user data from the page, as upstream's `GetUserDataBatch` answers it from
/// the cache the page's batch filled, and reads only what the user stored on
/// the version off the page. Nothing is stored, so no user-data key is
/// derived: the key read (`identity_ids`) exists to choose among stored rows
/// and to key a never-written row, which nothing here shows.
#[tokio::test]
async fn a_version_group_s_resume_derives_no_key_for_unwritten_versions() {
    record_statements();
    let harness = boot(&[
        "Film Alpha (1999)/Film Alpha (1999).mkv",
        "Film Gamma (2010)/Film Gamma (2010) - 1080p.mkv",
        "Film Gamma (2010)/Film Gamma (2010) - 2160p.mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let (status, views) = send(
        &router,
        &auth_header,
        "GET",
        &format!("/Users/{user_id}/Views"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "views: {views}");
    let movies = views["Items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["Name"] == "Movies"))
        .and_then(|item| item["Id"].as_str())
        .expect("the Movies view")
        .to_owned();
    let browse = format!(
        "/Items?userId={user_id}&parentId={movies}&includeItemTypes=Movie&recursive=true\
         &sortBy=Runtime,SortName&sortOrder=Ascending&limit=50"
    );
    let (status, warm) = send(&router, &auth_header, "GET", &browse, None).await;
    assert_eq!(status, StatusCode::OK, "browse: {warm}");
    let gammas = warm["Items"]
        .as_array()
        .expect("items")
        .iter()
        .filter(|item| item["Name"] == "Film Gamma (2010)")
        .count();
    assert_eq!(gammas, 1, "the versions list once: {warm}");

    clear_statements(VERSIONS_SPAN);
    let (status, page) = send(&router, &auth_header, "GET", &browse, None)
        .instrument(tracing::info_span!(VERSIONS_SPAN))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page, warm, "the recorded request answers as the warm one");
    let statements = statements_in(VERSIONS_SPAN);
    let listing = statements.join("\n");
    // The page's version group is read, so the resume had a group to fold,
    // and then the user data of the one version off the page, alone: the
    // grouped movie on the page answers with the page's own.
    let versions_read = statements
        .iter()
        .position(|s| s.contains(r#"AS "HasVersions""#))
        .unwrap_or_else(|| panic!("the page's versions are read:\n{listing}"));
    assert!(
        statements[versions_read..]
            .iter()
            .any(|s| s.contains(r#"FROM "UserData""#) && s.contains(r#""ItemId" IN (?2)"#)),
        "the version off the page is read, alone:\n{listing}"
    );
    assert!(
        !statements.iter().any(|s| s.contains("identity_ids")),
        "no user-data key is derived for a version nobody played:\n{listing}"
    );
}

/// The Live TV gate behind a views request, on a server whose database holds
/// the Live TV view: upstream's `IsLiveTvEnabled` asks its in-memory
/// `LiveTvOptions.TunerHosts`, so the tuner hosts are read once after a write
/// to them and not again while that answer is cached, and a tuner added or
/// removed through the dashboard's endpoints reaches the very next request.
#[tokio::test]
async fn the_live_tv_gate_reads_the_tuner_hosts_once_and_follows_their_writes() {
    record_statements();
    let harness = boot(&["Film Alpha (1999)/Film Alpha (1999).mkv"]).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let views_uri = format!("/Users/{user_id}/Views");

    let (listed, _) = live_tv_views(&router, &auth_header, &views_uri).await;
    assert!(!listed, "no tuner, no Live TV view");

    let playlist = std::path::Path::new(&harness.movies_dir).with_file_name("tuner.m3u");
    std::fs::write(
        &playlist,
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"one\" tvg-chno=\"1\",one\nhttp://tuner.invalid/one\n",
    )
    .expect("playlist");
    let (status, tuner) = send(
        &router,
        &auth_header,
        "POST",
        "/LiveTv/TunerHosts",
        Some(serde_json::json!({ "Type": "m3u", "Url": playlist.to_string_lossy() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tuner added: {tuner}");
    let tuner_id = tuner["Id"].as_str().expect("tuner id").to_owned();
    let (listed, _) = live_tv_views(&router, &auth_header, &views_uri).await;
    assert!(listed, "a tuner added reaches the next request");

    let (status, body) = send(
        &router,
        &auth_header,
        "DELETE",
        &format!("/LiveTv/TunerHosts?id={tuner_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "tuner deleted: {body}");
    // The Live TV view's row stays behind, so the gate is asked by
    // `ensure_live_tv_view`, by the playlists probe's scope and by
    // `without_disabled_live_tv`: one answer serves all three.
    let (listed, reads) = live_tv_views(&router, &auth_header, &views_uri).await;
    assert!(!listed, "a tuner removed reaches the next request");
    assert_eq!(
        reads.len(),
        1,
        "the delete dropped the cached answer, which is read once:\n{}",
        reads.join("\n")
    );
    let (listed, reads) = live_tv_views(&router, &auth_header, &views_uri).await;
    assert!(!listed);
    assert!(
        reads.is_empty(),
        "a warm request answers from memory:\n{}",
        reads.join("\n")
    );
}

/// `GET views_uri`, recorded inside [`LIVE_TV_SPAN`]: whether it lists the
/// Live TV view, and the statements it ran against the tuner hosts.
async fn live_tv_views(
    router: &axum::Router,
    auth_header: &str,
    views_uri: &str,
) -> (bool, Vec<String>) {
    clear_statements(LIVE_TV_SPAN);
    let (status, views) = send(router, auth_header, "GET", views_uri, None)
        .instrument(tracing::info_span!(LIVE_TV_SPAN))
        .await;
    assert_eq!(status, StatusCode::OK, "views: {views}");
    let listed = views["Items"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["CollectionType"] == "livetv"));
    let reads = statements_in(LIVE_TV_SPAN)
        .into_iter()
        .filter(|s| s.contains(r#""FerrofinLiveTvTunerHosts""#))
        .collect();
    (listed, reads)
}

/// A browse that names a parent reads the parent's row once: the parent
/// visibility check reads it whole (`SELECT *`), and nothing reads it again,
/// neither whole nor as the repository's view row (`Type`, `Data`, … and
/// whether it has linked children). Upstream's `GetItems` reads the parent
/// once (`GetParentItem`) and works from that item. Covered: the release
/// gate's runtime-sorted library browse, a library's own children, and a box
/// set's listing and recursive browse; a box set's recursive browse still
/// asks whether the set has linked children, the one thing its row does not
/// say.
#[tokio::test]
async fn a_browse_reads_its_parent_s_row_once() {
    record_statements();
    let harness = boot(&[
        "Film Alpha (1999)/Film Alpha (1999).mkv",
        "Film Beta (2004)/Film Beta (2004).mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let (status, views) = send(
        &router,
        &auth_header,
        "GET",
        &format!("/Users/{user_id}/Views"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "views: {views}");
    let movies = views["Items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["Name"] == "Movies"))
        .and_then(|item| item["Id"].as_str())
        .expect("the Movies view")
        .to_owned();
    let (status, films) = send(
        &router,
        &auth_header,
        "GET",
        &format!("/Items?userId={user_id}&recursive=true&includeItemTypes=Movie"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let ids: Vec<&str> = films["Items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["Id"].as_str())
        .collect();
    assert_eq!(ids.len(), 2, "{films}");
    let (status, set) = send(
        &router,
        &auth_header,
        "POST",
        &format!("/Collections?name=Pair&ids={}", ids.join(",")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "collection: {set}");
    let set = set["Id"].as_str().expect("the set's id").to_owned();

    // (request, its whole-row reads by id, its `LinkedChildren` probes, how
    // many items it answers)
    let browses = [
        (
            format!(
                "/Items?userId={user_id}&parentId={movies}&includeItemTypes=Movie\
                 &recursive=true&sortBy=Runtime,SortName&sortOrder=Ascending&limit=50"
            ),
            1,
            0,
            2,
        ),
        (
            format!("/Items?userId={user_id}&parentId={movies}"),
            1,
            0,
            2,
        ),
        // The set's listing also reads the user root, whose libraries bound
        // the linked members the user may see (`GetLinkedChildren(user)`).
        (format!("/Items?userId={user_id}&parentId={set}"), 2, 0, 2),
        // A recursive browse of the set still asks whether it has linked
        // children, which its row does not say.
        (
            format!("/Items?userId={user_id}&parentId={set}&recursive=true"),
            1,
            1,
            2,
        ),
    ];
    for (uri, whole_rows, probes, items) in browses {
        browse_reading_the_parent_once(&router, &auth_header, &uri, whole_rows, probes, items)
            .await;
    }
}

/// Sends `uri` warm, then again inside [`PARENT_SPAN`], and checks the
/// recorded request reads `whole_rows` rows whole by id, never the
/// repository's view row, and `probes` times whether a parent has linked
/// children, answering `items` items as the warm one does.
async fn browse_reading_the_parent_once(
    router: &axum::Router,
    auth_header: &str,
    uri: &str,
    whole_rows: usize,
    probes: usize,
    items: i64,
) {
    let (status, warm) = send(router, auth_header, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {warm}");
    assert_eq!(warm["TotalRecordCount"], items, "{uri}: {warm}");
    clear_statements(PARENT_SPAN);
    let (status, page) = send(router, auth_header, "GET", uri, None)
        .instrument(tracing::info_span!(PARENT_SPAN))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page, warm, "the recorded request answers as the warm one");
    let statements = statements_in(PARENT_SPAN);
    let listing = statements.join("\n");
    let count = |needle: &str| statements.iter().filter(|s| s.contains(needle)).count();
    assert_eq!(
        count(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1 AND "Id" <> ?2"#),
        whole_rows,
        "{uri}: the parent's row is read once:\n{listing}"
    );
    assert_eq!(
        count(r#"AS "_HasLinkedChildren" FROM "BaseItems" WHERE "Id" = ?1"#),
        0,
        "{uri}: the scope works from the row the handler read:\n{listing}"
    );
    assert_eq!(
        count(r#"SELECT EXISTS (SELECT 1 FROM "LinkedChildren" WHERE "ParentId" = ?1)"#),
        probes,
        "{uri}: linked children are looked up only where they scope the browse:\n{listing}"
    );
}

/// With the library set warm, a library disabled from the dashboard leaves
/// the user's scope on the very next request, and comes back when enabled:
/// the options write drops the cached set the scope now reads `Enabled` from.
async fn a_dashboard_toggle_reaches_the_next_request(
    harness: &Harness,
    router: &axum::Router,
    auth_header: &str,
    user_id: &str,
) {
    let views_uri = format!("/Users/{user_id}/Views");
    let movies_in_scope = async || {
        let (status, page) = send(
            router,
            auth_header,
            "GET",
            &format!("/Items?userId={user_id}&recursive=true&includeItemTypes=Movie&limit=0"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "browse: {page}");
        page["TotalRecordCount"].as_i64()
    };
    assert_eq!(movies_in_scope().await, Some(2));
    let (status, folders) = send(router, auth_header, "GET", "/Library/VirtualFolders", None).await;
    assert_eq!(status, StatusCode::OK, "{folders}");
    let movies = folders
        .as_array()
        .and_then(|folders| folders.iter().find(|folder| folder["Name"] == "Movies"))
        .expect("the Movies library")
        .clone();
    let library = uuid::Uuid::parse_str(movies["ItemId"].as_str().expect("ItemId")).expect("id");
    for (enabled, expected) in [(false, 0), (true, 2)] {
        // The views' visibility check loads the set again after a toggle.
        let (status, _) = send(router, auth_header, "GET", &views_uri, None).await;
        assert_eq!(status, StatusCode::OK);
        let set = harness
            .db
            .cached_libraries()
            .expect("the set is warm before the toggle");
        assert_eq!(
            set.options.get(&library).map(|options| options.enabled),
            Some(!enabled),
            "the set holds the value the toggle has to replace"
        );
        let mut options = movies["LibraryOptions"].clone();
        options["Enabled"] = serde_json::json!(enabled);
        let (status, body) = send(
            router,
            auth_header,
            "POST",
            "/Library/VirtualFolders/LibraryOptions",
            Some(serde_json::json!({"Id": movies["ItemId"], "LibraryOptions": options})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "options saved: {body}");
        assert_eq!(
            movies_in_scope().await,
            Some(expected),
            "Enabled = {enabled} reaches the next request"
        );
    }
}

#[tokio::test]
async fn a_playback_start_leaves_the_now_playing_item_to_the_first_read() {
    record_statements();
    let harness = boot(&["Film Alpha (1999)/Film Alpha (1999).mkv"]).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let (status, films) = send(
        &router,
        &auth_header,
        "GET",
        &format!("/Items?userId={user_id}&recursive=true&includeItemTypes=Movie"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let film = films["Items"][0]["Id"]
        .as_str()
        .expect("the film")
        .to_owned();

    // The bench's playback screen body (gates/bench/screens.js).
    let report = serde_json::json!({
        "PositionTicks": 0, "ItemId": film, "MediaSourceId": film, "PlaySessionId": "ps-1",
        "PlayMethod": "DirectPlay", "CanSeek": true, "IsPaused": false, "IsMuted": false,
        "VolumeLevel": 100, "RepeatMode": "RepeatNone",
    });
    let start = playing_statements(
        &router,
        &auth_header,
        "POST",
        "/Sessions/Playing",
        Some(report),
    )
    .await;
    assert_eq!(
        build_reads(&start),
        Vec::<&str>::new(),
        "the start report builds no NowPlayingItem: {start:#?}"
    );
    assert!(
        row_reads_by_id(&start) >= 1,
        "the report reads the item's row: {start:#?}"
    );

    // The first read builds it: the media source's streams and the item's
    // own tables, from the row the report read, so the row is not read again.
    let first = playing_statements(&router, &auth_header, "GET", "/Sessions", None).await;
    assert_eq!(
        build_reads(&first),
        [
            "AttachmentStreamInfos",
            "BaseItemImageInfos",
            "Chapters",
            "MediaStreamInfos",
            "TrickplayInfos"
        ],
        "{first:#?}"
    );
    assert_eq!(
        row_reads_by_id(&first),
        0,
        "the item's row is not read again: {first:#?}"
    );
    // The media-source lookup and the DTO build share one read of the
    // film's version group (gl-1248).
    assert_eq!(
        first
            .iter()
            .filter(|statement| statement.contains(r#"WHERE b."PrimaryVersionId" IN ("#))
            .count(),
        1,
        "the version group is read once: {first:#?}"
    );

    // A later read copies the item it built.
    let second = playing_statements(&router, &auth_header, "GET", "/Sessions", None).await;
    assert_eq!(build_reads(&second), Vec::<&str>::new(), "{second:#?}");
    let (status, sessions) = send(&router, &auth_header, "GET", "/Sessions", None).await;
    assert_eq!(status, StatusCode::OK);
    let shown = sessions
        .as_array()
        .and_then(|list| list.iter().find_map(|s| s["NowPlayingItem"]["Id"].as_str()))
        .expect("a session shows the film");
    assert_eq!(shown, film);
}

/// A start and a stop each read the item's row once, in the session manager:
/// the playback loggers write their entries from the event's `MediaInfo`
/// instead of reading the row again, and name the item as before (gl-1392).
#[tokio::test]
async fn a_playback_start_and_stop_read_the_item_s_row_once() {
    record_statements();
    let harness = boot(&["Film Alpha (1999)/Film Alpha (1999).mkv"]).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let (status, films) = send(
        &router,
        &auth_header,
        "GET",
        &format!("/Items?userId={user_id}&recursive=true&includeItemTypes=Movie"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let film = films["Items"][0]["Id"].as_str().expect("the film");

    let start = playing_statements(
        &router,
        &auth_header,
        "POST",
        "/Sessions/Playing",
        Some(serde_json::json!({"ItemId": film})),
    )
    .await;
    assert_eq!(row_reads_by_id(&start), 1, "{start:#?}");
    let stop = playing_statements(
        &router,
        &auth_header,
        "POST",
        "/Sessions/Playing/Stopped",
        Some(serde_json::json!({"ItemId": film, "PositionTicks": 600_000_000})),
    )
    .await;
    assert_eq!(row_reads_by_id(&stop), 1, "{stop:#?}");

    let (status, page) = send(
        &router,
        &auth_header,
        "GET",
        "/System/ActivityLog/Entries?limit=100",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let playback: Vec<(&str, &str, &str)> = page["Items"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|entry| {
            let type_ = entry["Type"].as_str()?;
            type_.contains("Playback").then(|| {
                (
                    type_,
                    entry["Name"].as_str().unwrap_or_default(),
                    entry["ItemId"].as_str().unwrap_or_default(),
                )
            })
        })
        .collect();
    assert_eq!(
        playback,
        [
            (
                "VideoPlaybackStopped",
                "admin has finished playing Film Alpha (1999) on Test Rig",
                film
            ),
            (
                "VideoPlayback",
                "admin is playing Film Alpha (1999) on Test Rig",
                film
            ),
        ],
        "{page}"
    );
}

/// Sends a request inside [`PLAYING_SPAN`] and returns its statements.
async fn playing_statements(
    router: &axum::Router,
    auth_header: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Vec<String> {
    clear_statements(PLAYING_SPAN);
    let (status, response) = send(router, auth_header, method, uri, body)
        .instrument(tracing::info_span!(PLAYING_SPAN))
        .await;
    assert!(status.is_success(), "{method} {uri}: {status} {response}");
    statements_in(PLAYING_SPAN)
}

/// The tables a `NowPlayingItem` build reads that nothing else in these
/// requests does, sorted.
fn build_reads(statements: &[String]) -> Vec<&'static str> {
    let tables = [
        "MediaStreamInfos",
        "AttachmentStreamInfos",
        "BaseItemImageInfos",
        "Chapters",
        "TrickplayInfos",
    ];
    statements
        .iter()
        .filter_map(|statement| {
            tables
                .into_iter()
                .find(|table| statement.starts_with(&format!(r#"SELECT * FROM "{table}""#)))
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// How many of `statements` read one item's whole row by id
/// (`get_item_by_id`, `retrieve_item`).
fn row_reads_by_id(statements: &[String]) -> usize {
    statements
        .iter()
        .filter(|statement| statement.contains(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#))
        .count()
}

/// `GET /Sessions` asks whether the caller is an administrator and may control
/// other users' sessions, and with `controllableByUserId` whether that user
/// shares device control. Upstream reads all three from the `User` it holds
/// (`SessionManager.GetSessions`); here they come from the policy cache, so a
/// warm listing reads no `Permissions` or `Preferences` row and reads the
/// caller's own row once, the `controllableByUserId` naming the caller
/// included. A policy saved through the API still reaches the very next
/// listing.
#[tokio::test]
async fn a_sessions_listing_reads_permissions_from_the_policy_cache() {
    record_statements();
    let harness = boot(&[]).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (admin, _) = sign_in(&router, ADMIN_USER, ADMIN_PASSWORD, "rig-admin").await;
    let (status, created) = send(
        &router,
        &admin,
        "POST",
        "/Users/New",
        Some(serde_json::json!({ "Name": "viewer", "Password": "viewer-pw" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "user created: {created}");
    let (viewer, viewer_id) = sign_in(&router, "viewer", "viewer-pw", "rig-viewer").await;
    let devices = |sessions: &serde_json::Value| -> Vec<String> {
        let mut ids: Vec<String> = sessions
            .as_array()
            .expect("a session list")
            .iter()
            .filter_map(|session| session["DeviceId"].as_str().map(str::to_owned))
            .collect();
        ids.sort();
        ids
    };

    // Warm: the first listings leave both callers' policies cached.
    for header in [&admin, &viewer] {
        let (status, sessions) = send(&router, header, "GET", "/Sessions", None).await;
        assert_eq!(status, StatusCode::OK, "{sessions}");
    }
    let controllable = format!("/Sessions?controllableByUserId={viewer_id}");
    for (header, uri, expected) in [
        (&admin, "/Sessions", &["rig-admin", "rig-viewer"][..]),
        (&viewer, "/Sessions", &["rig-viewer"][..]),
        // No session here has a live connection, so none is controllable.
        (&viewer, controllable.as_str(), &[][..]),
    ] {
        clear_statements(SESSIONS_SPAN);
        let (status, sessions) = send(&router, header, "GET", uri, None)
            .instrument(tracing::info_span!(SESSIONS_SPAN))
            .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {sessions}");
        assert_eq!(devices(&sessions), expected, "{uri}: {sessions}");
        let statements = statements_in(SESSIONS_SPAN);
        assert!(
            !statements
                .iter()
                .any(|s| s.contains(r#"FROM "Permissions""#) || s.contains(r#"FROM "Preferences""#)),
            "{uri} reads the policy from the cache: {statements:#?}"
        );
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.contains(r#"FROM "Users""#))
                .count(),
            1,
            "{uri} reads the caller's row once: {statements:#?}"
        );
    }

    // The viewer made an administrator sees every session on the next
    // listing, and only its own again once that is taken back.
    let (status, user) = send(&router, &admin, "GET", &format!("/Users/{viewer_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{user}");
    let mut policy = user["Policy"].clone();
    for (is_admin, expected) in [
        (true, &["rig-admin", "rig-viewer"][..]),
        (false, &["rig-viewer"][..]),
    ] {
        policy["IsAdministrator"] = serde_json::json!(is_admin);
        let (status, body) = send(
            &router,
            &admin,
            "POST",
            &format!("/Users/{viewer_id}/Policy"),
            Some(policy.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "policy saved: {body}");
        let (status, sessions) = send(&router, &viewer, "GET", "/Sessions", None).await;
        assert_eq!(status, StatusCode::OK, "{sessions}");
        assert_eq!(
            devices(&sessions),
            expected,
            "IsAdministrator = {is_admin} reaches the next listing"
        );
    }
}

/// The user's views on a server holding the Live TV view and the user's
/// playlists view (gl-1322). Upstream's `GetNamedView` finds each row with
/// `GetItemById`, from its item cache. Here the listing of view rows the read
/// takes holds both, so a warm read looks neither up by id. A row deleted
/// since is made again on the next read, as `GetNamedView` makes it.
#[tokio::test]
async fn a_warm_views_read_finds_its_view_rows_in_its_listing() {
    record_statements();
    let harness = boot(&["Film Alpha (1999)/Film Alpha (1999).mkv"]).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    add_tuner_and_playlist(&harness, &router, &auth_header, &user_id).await;
    let views_uri = format!("/Users/{user_id}/Views");
    let view_ids = |views: &serde_json::Value| -> Vec<(String, String)> {
        views["Items"]
            .as_array()
            .expect("views")
            .iter()
            .map(|view| {
                (
                    view["CollectionType"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    view["Id"].as_str().expect("view id").to_owned(),
                )
            })
            .collect()
    };

    // Cold: the first read makes both view rows.
    let (status, cold) = send(&router, &auth_header, "GET", &views_uri, None).await;
    assert_eq!(status, StatusCode::OK, "views: {cold}");
    let listed = view_ids(&cold);
    let kinds: Vec<&str> = listed.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["livetv", "movies", "playlists"], "{cold}");

    let user = uuid::Uuid::parse_str(&user_id).expect("user id");
    clear_statements(VIEW_ROWS_SPAN);
    let views = harness
        .wired
        .state
        .user_views
        .get_user_views(user)
        .instrument(tracing::info_span!(VIEW_ROWS_SPAN))
        .await
        .expect("views");
    assert_eq!(views.len(), 3, "{views:?}");
    let statements = statements_in(VIEW_ROWS_SPAN);
    let listing = statements.join("\n");
    assert!(
        !statements
            .iter()
            .any(|s| s.contains(r#"FROM "BaseItems" WHERE "Id" = ?1"#)),
        "a warm read looks no view row up by id:\n{listing}"
    );
    // It finds both rows, so it writes neither and lists the views once.
    assert!(
        !statements
            .iter()
            .any(|s| s.contains(r#"INSERT INTO "BaseItems""#)),
        "a warm read writes no view row:\n{listing}"
    );
    assert_eq!(
        statements
            .iter()
            .filter(|s| s.contains(r#"ORDER BY bi."SortName" ASC, bi."Name" ASC"#))
            .count(),
        1,
        "a warm read lists the view rows once:\n{listing}"
    );

    // Each row deleted is made again by the next read, under the same id.
    for (kind, id) in listed.iter().filter(|(kind, _)| kind != "movies") {
        let id = uuid::Uuid::parse_str(id).expect("view id");
        sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(ferrofin_db::store::guid_to_db(id))
            .execute(harness.db.writer())
            .await
            .expect("view row deleted");
        let (status, views) = send(&router, &auth_header, "GET", &views_uri, None).await;
        assert_eq!(status, StatusCode::OK, "views: {views}");
        assert_eq!(view_ids(&views), listed, "the {kind} view is back: {views}");
    }
}

/// Adds an M3U tuner, so the Live TV view is listed, and a playlist of the
/// library's movie owned by `user_id`, so the user's Playlists view is.
async fn add_tuner_and_playlist(
    harness: &Harness,
    router: &axum::Router,
    auth_header: &str,
    user_id: &str,
) {
    let tuner = std::path::Path::new(&harness.movies_dir).with_file_name("tuner.m3u");
    std::fs::write(
        &tuner,
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"one\" tvg-chno=\"1\",one\nhttp://tuner.invalid/one\n",
    )
    .expect("tuner playlist");
    let (status, body) = send(
        router,
        auth_header,
        "POST",
        "/LiveTv/TunerHosts",
        Some(serde_json::json!({ "Type": "m3u", "Url": tuner.to_string_lossy() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tuner added: {body}");
    let (status, movies) = send(
        router,
        auth_header,
        "GET",
        &format!("/Items?userId={user_id}&includeItemTypes=Movie&recursive=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "movies: {movies}");
    let movie = movies["Items"][0]["Id"]
        .as_str()
        .expect("a movie")
        .to_owned();
    let (status, body) = send(
        router,
        auth_header,
        "POST",
        "/Playlists",
        Some(serde_json::json!({ "Name": "Mine", "Ids": [movie], "UserId": user_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "playlist created: {body}");
}

/// A page showing provider ids, a movie's own page, and a page showing only
/// its links each read the page's `BaseItemProviders` rows once (gl-1323).
/// The DTO's `ProviderIds` and the key of the user data the user never wrote
/// come from the same rows. The key takes a provider id only where upstream's
/// row was read with them (`.Include(e => e.Provider)`: `ApplyNavigations` for
/// `ItemFields.ProviderIds`, and `RetrieveItem`). So `ExternalUrls` alone reads
/// them for the links, and the key stays the movie's id. The similar-items
/// routes read them whatever `fields` says (`SimilarItemsManager.GetSimilarItemsAsync`
/// adds the field), so their key is the provider id (gl-2075).
#[tokio::test]
async fn an_item_page_reads_its_provider_ids_once() {
    record_statements();
    let harness = boot(&[
        "Heat (1995) [tmdbid-949]/Heat (1995).mkv",
        "Ronin (1998) [tmdbid-8195]/Ronin (1998).mkv",
    ])
    .await;
    // The shared genre makes each film similar to the other.
    for folder in ["Heat (1995) [tmdbid-949]", "Ronin (1998) [tmdbid-8195]"] {
        let nfo = std::path::Path::new(&harness.movies_dir)
            .join(folder)
            .join("movie.nfo");
        std::fs::write(nfo, "<movie><genre>Crime</genre></movie>").expect("nfo");
    }
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let list = |fields: &str| {
        format!(
            "/Items?userId={user_id}&recursive=true&includeItemTypes=Movie&sortBy=SortName\
             &fields={fields}"
        )
    };
    let (status, films) = send(&router, &auth_header, "GET", &list("ProviderIds"), None).await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let film = films["Items"][0]["Id"]
        .as_str()
        .expect("the film")
        .to_owned();
    let seed = films["Items"][1]["Id"].as_str().expect("the other film");
    let similar =
        |route: &str, query: &str| format!("/{route}/{seed}/Similar?userId={user_id}{query}");
    // `Guid.ToString()`: the key a never-written row is keyed by without
    // provider ids.
    let film_key = uuid::Uuid::parse_str(&film).expect("guid").to_string();

    for (uri, tmdb, key) in [
        (list("ProviderIds"), Some("949"), "949"),
        (
            format!("/Items/{film}?userId={user_id}"),
            Some("949"),
            "949",
        ),
        (list("ExternalUrls"), None, film_key.as_str()),
        (similar("Items", ""), Some("949"), "949"),
        (similar("Movies", "&fields=Overview"), Some("949"), "949"),
        (similar("Trailers", ""), Some("949"), "949"),
    ] {
        clear_statements(PROVIDERS_SPAN);
        let (status, body) = send(&router, &auth_header, "GET", &uri, None)
            .instrument(tracing::info_span!(PROVIDERS_SPAN))
            .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let dto = body.get("Items").map_or(&body, |items| &items[0]);
        assert_eq!(dto["Id"], film.as_str(), "{uri}: {body}");
        assert_eq!(dto["ProviderIds"]["Tmdb"].as_str(), tmdb, "{uri}: {body}");
        assert_eq!(dto["UserData"]["Key"], key, "{uri}: {body}");
        let statements = statements_in(PROVIDERS_SPAN);
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.contains(r#"FROM "BaseItemProviders""#))
                .count(),
            1,
            "{uri} reads the provider ids once: {statements:#?}"
        );
    }
}

/// `POST /Items/{id}/PlaybackInfo` on a movie in two versions. Upstream's
/// `GetStaticMediaSources` (`MediaSourceManager.cs:383-423`) builds each
/// version's source from the streams its item holds, and runs
/// `SetDefaultAudioAndSubtitleStreamIndices` once per source over the same
/// item and user, its `GetUserData` answered from the user-data cache. Here
/// the group's streams and attachments are read in one statement each, the
/// user's remembered tracks once for the item, and the forced-probe check
/// (`GetPlaybackMediaSources`' `.strm` or missing-stream test) works from the
/// row the handler read rather than reading it again.
#[tokio::test]
async fn a_playback_info_reads_a_version_group_once() {
    record_statements();
    let harness = boot(&[
        "Film Gamma (2010)/Film Gamma (2010) - 1080p.mkv",
        "Film Gamma (2010)/Film Gamma (2010) - 2160p.mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let (status, films) = send(
        &router,
        &auth_header,
        "GET",
        &format!(
            "/Items?userId={user_id}&recursive=true&includeItemTypes=Movie&fields=MediaSources"
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let film = films["Items"][0]["Id"]
        .as_str()
        .expect("the film")
        .to_owned();
    let versions: Vec<uuid::Uuid> = films["Items"][0]["MediaSources"]
        .as_array()
        .expect("media sources")
        .iter()
        .map(|source| uuid::Uuid::parse_str(source["Id"].as_str().expect("id")).expect("a GUID"))
        .collect();
    assert_eq!(versions.len(), 2, "the film lists both versions: {films}");
    // The test files hold no streams: give each version its video and audio,
    // so the playback does not force a probe of them.
    save_video_and_audio(&harness.db, &versions).await;

    let uri = format!("/Items/{film}/PlaybackInfo?userId={user_id}");
    let (status, warm) = send(
        &router,
        &auth_header,
        "POST",
        &uri,
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "playback info: {warm}");
    clear_statements(PLAYBACK_INFO_SPAN);
    let (status, info) = send(
        &router,
        &auth_header,
        "POST",
        &uri,
        Some(serde_json::json!({})),
    )
    .instrument(tracing::info_span!(PLAYBACK_INFO_SPAN))
    .await;
    assert_eq!(status, StatusCode::OK, "playback info: {info}");
    let sources = info["MediaSources"].as_array().expect("media sources");
    assert_eq!(sources.len(), 2, "both versions are sources: {info}");
    assert!(
        sources
            .iter()
            .all(|source| source["DefaultAudioStreamIndex"] == 1),
        "each source still has its audio default: {info}"
    );
    let statements = statements_in(PLAYBACK_INFO_SPAN);
    let listing = statements.join("\n");
    let reads = |table: &str| {
        statements
            .iter()
            .filter(|s| s.starts_with(&format!(r#"SELECT * FROM "{table}""#)))
            .count()
    };
    assert_eq!(
        reads("MediaStreamInfos"),
        1,
        "the versions' streams are read in one statement:\n{listing}"
    );
    assert_eq!(
        reads("AttachmentStreamInfos"),
        1,
        "the versions' attachments are read in one statement:\n{listing}"
    );
    assert_eq!(
        statements
            .iter()
            .filter(|s| s.contains(r#"FROM "UserData" WHERE "ItemId" = ?1 AND "UserId" = ?2"#))
            .count(),
        1,
        "the remembered tracks are read once, for the item:\n{listing}"
    );
    assert_eq!(
        row_reads_by_id(&statements),
        0,
        "the probe check reads no row the handler holds:\n{listing}"
    );
}

/// Stores a video and an audio stream on each of `items`.
async fn save_video_and_audio(db: &Database, items: &[uuid::Uuid]) {
    let streams = ferrofin_core::FerrofinMediaStreamRepository::new(db.clone());
    for item in items {
        let stream = |index, stream_type: MediaStreamType| MediaStreamInfoEntity {
            item_id: ferrofin_db::store::guid_to_db(*item),
            stream_index: index,
            stream_type: stream_type.json_value(),
            ..MediaStreamInfoEntity::default()
        };
        streams
            .save_media_streams(
                *item,
                &[
                    stream(0, MediaStreamType::Video),
                    stream(1, MediaStreamType::Audio),
                ],
            )
            .await
            .expect("save streams");
    }
}

/// A series' episodes and seasons with `ExternalUrls` read the series'
/// provider ids, which their links are built from, in the same
/// `BaseItemProviders` query as their own (gl-1390): with or without user
/// data, with `ProviderIds`, on the episode's own page, and on a page that
/// lists the series too. The user-data key still derives from the series'
/// ids, as without the field.
#[tokio::test]
async fn an_episode_page_reads_its_series_provider_ids_with_its_own() {
    record_statements();
    let harness = boot(&["Heat (1995)/Heat (1995).mkv"]).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let series = scan_a_show(&harness, &router, &auth_header, &user_id).await;
    let series = series.as_str();
    let shows = |path: &str, query: &str| format!("/Shows/{series}/{path}?userId={user_id}{query}");
    let (status, plain) = send(&router, &auth_header, "GET", &shows("Episodes", ""), None).await;
    assert_eq!(status, StatusCode::OK, "episodes: {plain}");
    let episode = plain["Items"][0]["Id"].as_str().expect("the episode");
    // The series' Tvdb id, then the season's (and the episode's) number.
    let episode_key = Some("81189001001");
    assert_eq!(plain["Items"][0]["UserData"]["Key"].as_str(), episode_key);
    let episode_link = "https://www.themoviedb.org/tv/1396/season/1/episode/1";
    let season_link = "https://www.themoviedb.org/tv/1396/season/1";
    let mixed = |order: &str| {
        format!(
            "/Items?userId={user_id}&recursive=true&includeItemTypes=Series,Episode\
             &fields=ProviderIds,ExternalUrls&sortBy=SortName&sortOrder={order}"
        )
    };

    // (uri, the kind checked, its link, its key). `ProviderIds` and the
    // item's own page hand the page's rows, the series' with them, to the
    // user-data key; a page holding the series too projects it first in one
    // of the two orders.
    for (uri, kind, link, key) in [
        (
            shows("Episodes", "&fields=ExternalUrls"),
            "Episode",
            episode_link,
            episode_key,
        ),
        (
            shows("Episodes", "&fields=ExternalUrls&enableUserData=false"),
            "Episode",
            episode_link,
            None,
        ),
        (
            shows("Episodes", "&fields=ProviderIds,ExternalUrls"),
            "Episode",
            episode_link,
            episode_key,
        ),
        (
            format!("/Items/{episode}?userId={user_id}"),
            "Episode",
            episode_link,
            episode_key,
        ),
        (
            shows("Seasons", "&fields=ExternalUrls"),
            "Season",
            season_link,
            Some("81189001"),
        ),
        (mixed("Ascending"), "Episode", episode_link, episode_key),
        (mixed("Descending"), "Episode", episode_link, episode_key),
    ] {
        clear_statements(SERIES_PROVIDERS_SPAN);
        let (status, body) = send(&router, &auth_header, "GET", &uri, None)
            .instrument(tracing::info_span!(SERIES_PROVIDERS_SPAN))
            .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let dtos = body["Items"]
            .as_array()
            .map_or_else(|| vec![&body], |items| items.iter().collect());
        let dto = dtos
            .iter()
            .find(|dto| dto["Type"] == kind)
            .unwrap_or_else(|| panic!("{uri}: a {kind}: {body}"));
        assert!(
            dto["ExternalUrls"]
                .as_array()
                .is_some_and(|links| links.iter().any(|found| found["Url"] == link)),
            "{uri}: the series' Tmdb id builds the link: {body}"
        );
        assert_eq!(dto["UserData"]["Key"].as_str(), key, "{uri}: {body}");
        if uri.contains("includeItemTypes=Series") {
            let listed = dtos
                .iter()
                .find(|dto| dto["Type"] == "Series")
                .unwrap_or_else(|| panic!("{uri}: the series is listed: {body}"));
            assert_eq!(listed["ProviderIds"]["Tmdb"], "1396", "{uri}: {body}");
        }
        let statements = statements_in(SERIES_PROVIDERS_SPAN);
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.contains(r#"FROM "BaseItemProviders""#))
                .count(),
            1,
            "{uri} runs one BaseItemProviders IN-query: {statements:#?}"
        );
    }
}

/// A playlist's listing reads its member rows once, and the playlist itself
/// reads none (gl-1492). The listing used to read every member's row a second
/// time, by id, for its visibility check, and `ItemIds` read whole rows for
/// their ids.
#[tokio::test]
async fn a_playlist_read_reads_its_member_rows_once() {
    record_statements();
    let harness = boot(&[
        "Film Alpha (1999)/Film Alpha (1999).mkv",
        "Film Beta (2000)/Film Beta (2000).mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let (status, films) = send(
        &router,
        &auth_header,
        "GET",
        &format!(
            "/Items?userId={user_id}&recursive=true&includeItemTypes=Movie&sortBy=ProductionYear"
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let [alpha, beta] =
        [0, 1].map(|i| films["Items"][i]["Id"].as_str().expect("a film").to_owned());
    let (status, created) = send(
        &router,
        &auth_header,
        "POST",
        "/Playlists",
        Some(
            serde_json::json!({ "Name": "Twice", "Ids": [alpha, beta, alpha], "UserId": user_id }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "playlist created: {created}");
    let playlist = created["Id"].as_str().expect("playlist id");

    let read = async |uri: String| {
        clear_statements(PLAYLIST_SPAN);
        let (status, body) = send(&router, &auth_header, "GET", &uri, None)
            .instrument(tracing::info_span!(PLAYLIST_SPAN))
            .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        (body, statements_in(PLAYLIST_SPAN))
    };
    let member_rows = |statements: &[String]| {
        statements
            .iter()
            .filter(|s| s.starts_with("SELECT ch.*"))
            .count()
    };
    // `retrieve_items`' `IN (?, …)`, not the hierarchy walk's `IN (SELECT …)`.
    let rows_by_id = |statements: &[String]| {
        statements
            .iter()
            .filter(|s| s.contains(r#"SELECT * FROM "BaseItems" WHERE "Id" IN (?"#))
            .count()
    };

    let (page, statements) =
        read(format!("/Playlists/{playlist}/Items?startIndex=1&limit=1")).await;
    assert_eq!(page["TotalRecordCount"], 3, "{page}");
    assert_eq!(page["StartIndex"], 1, "{page}");
    assert_eq!(page["Items"][0]["Id"], beta.as_str(), "{page}");
    assert_eq!(page["Items"][0]["PlaylistItemId"], beta.as_str(), "{page}");
    assert_eq!(member_rows(&statements), 1, "{statements:#?}");
    assert_eq!(rows_by_id(&statements), 0, "{statements:#?}");

    let (dto, statements) = read(format!("/Playlists/{playlist}")).await;
    assert_eq!(
        dto["ItemIds"],
        serde_json::json!([alpha, beta, alpha]),
        "{dto}"
    );
    assert_eq!(member_rows(&statements), 0, "{statements:#?}");
    assert_eq!(rows_by_id(&statements), 0, "{statements:#?}");
}

/// A movie page's credits for users with and without parental limits
/// (gl-2182). Upstream's `AttachPeople` keeps the persons `IsVisible(user)`
/// passes, and for a person that is `IsParentalAllowed` with the allowed tags
/// skipped: an unrated person is never blocked (`IItemByName`), so only a
/// blocked tag or a rating above the user's limit hides one. For a user with
/// neither, asking for `People` reads no whole `BaseItems` row the page did
/// not read already; a user with a blocked tag one person carries, or a limit
/// below another's rating, still has the rows read and loses that person.
#[tokio::test]
async fn a_page_s_credits_read_no_person_row_without_a_parental_limit() {
    record_statements();
    let harness = boot(&["Heat (1995)/Heat (1995).mkv"]).await;
    std::fs::write(
        std::path::Path::new(&harness.movies_dir).join("Heat (1995)/movie.nfo"),
        "<movie><title>Heat</title>\
         <actor><name>Ada</name><type>Actor</type></actor>\
         <actor><name>Ben</name><type>Actor</type></actor>\
         <actor><name>Cy</name><type>Actor</type></actor></movie>",
    )
    .expect("nfo");
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (admin, admin_id) = sign_in_and_scan(&harness, &router).await;
    let page = |user_id: &str, people: bool| {
        format!(
            "/Items?userId={user_id}&recursive=true&includeItemTypes=Movie{}",
            if people { "&fields=People" } else { "" }
        )
    };
    let (status, films) = send(&router, &admin, "GET", &page(&admin_id, true), None).await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let person = |name: &str| {
        films["Items"][0]["People"]
            .as_array()
            .expect("People")
            .iter()
            .find(|p| p["Name"] == name)
            .and_then(|p| p["Id"].as_str())
            .unwrap_or_else(|| panic!("{name} credited: {films}"))
            .to_owned()
    };

    // Ben carries a tag, Cy a rating above PG-13's.
    for (name, field, value) in [
        ("Ben", "Tags", serde_json::json!(["Private"])),
        ("Cy", "OfficialRating", serde_json::json!("R")),
    ] {
        edit_item(&router, &admin, &admin_id, &person(name), (field, value)).await;
    }

    let users = [
        (admin.clone(), admin_id.clone(), &["Ada", "Ben", "Cy"][..]),
        {
            let blocked = ("BlockedTags", serde_json::json!(["private"]));
            let (header, id) = limited_user(&router, &admin, "tagged", blocked).await;
            (header, id, &["Ada", "Cy"][..])
        },
        {
            let limit = ("MaxParentalRating", serde_json::json!(13));
            let (header, id) = limited_user(&router, &admin, "rated", limit).await;
            (header, id, &["Ada", "Ben"][..])
        },
    ];

    // Whole `BaseItems` rows: `retrieve_items`' and the hierarchy walk's.
    let row_reads = |statements: &[String]| {
        statements
            .iter()
            .filter(|s| s.contains(r#"SELECT * FROM "BaseItems""#))
            .count()
    };
    for (header, user_id, expected) in users {
        let mut reads = Vec::new();
        for people in [false, true] {
            let uri = page(&user_id, people);
            // Warm: the policy and library caches the recorded read finds.
            let (status, body) = send(&router, &header, "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            clear_statements(PEOPLE_SPAN);
            let (status, body) = send(&router, &header, "GET", &uri, None)
                .instrument(tracing::info_span!(PEOPLE_SPAN))
                .await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            let statements = statements_in(PEOPLE_SPAN);
            reads.push((row_reads(&statements), statements));
            if people {
                let names: Vec<_> = body["Items"][0]["People"]
                    .as_array()
                    .expect("People")
                    .iter()
                    .map(|p| p["Name"].as_str().expect("Name"))
                    .collect();
                assert_eq!(names, expected, "{uri}: {body}");
            }
        }
        let [(without, _), (with, statements)] = <[_; 2]>::try_from(reads).expect("two reads");
        if expected.len() == 3 {
            assert_eq!(
                with, without,
                "no limit: the credits read no person row: {statements:#?}"
            );
        } else {
            assert!(
                with > without,
                "a limit: the credits' rows are read: {statements:#?}"
            );
        }
    }
}

/// The films [`many_pages`] lists: one with a cast, one in two versions.
const PAGE_FILMS: [&str; 3] = [
    "Heat (1995) [tmdbid-949]/Heat (1995).mkv",
    "Ronin (1998)/Ronin (1998) - 1080p.mkv",
    "Ronin (1998)/Ronin (1998) - 2160p.mkv",
];

/// Scans [`PAGE_FILMS`] and a show, and returns what to ask for, each a name,
/// an authorization header and a URI: the page of every item, a list with many
/// fields and one with none, for the administrator and for a user with a
/// blocked tag, and the lists for an API key, which has no user.
async fn many_pages(harness: &Harness, router: &axum::Router) -> Vec<(String, String, String)> {
    std::fs::write(
        std::path::Path::new(&harness.movies_dir).join("Heat (1995) [tmdbid-949]/movie.nfo"),
        "<movie><title>Heat</title><genre>Crime</genre><studio>Regency</studio>\
         <actor><name>Ada</name><type>Actor</type></actor>\
         <actor><name>Ben</name><type>Actor</type></actor></movie>",
    )
    .expect("nfo");
    let (admin, admin_id) = sign_in_and_scan(harness, router).await;
    scan_a_show(harness, router, &admin, &admin_id).await;
    let blocked = ("BlockedTags", serde_json::json!(["private"]));
    let (limited, limited_id) = limited_user(router, &admin, "limited", blocked).await;
    let (status, _) = send(router, &admin, "POST", "/Auth/Keys?app=pages", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, keys) = send(router, &admin, "GET", "/Auth/Keys", None).await;
    let key = keys["Items"][0]["AccessToken"].as_str().expect("the key");
    let key = format!(r#"MediaBrowser Token="{key}""#);

    let plain =
        "/Items?recursive=true&includeItemTypes=Movie,Series,Season,Episode&sortBy=SortName";
    let many = format!(
        "{plain}&fields=People,MediaSources,MediaSourceCount,Chapters,Trickplay,ProviderIds,\
         ExternalUrls,Genres,Studios,SeriesStudio,ChildCount,RecursiveItemCount,\
         SpecialFeatureCount,CanDelete,CanDownload,Settings,Path,PrimaryImageAspectRatio"
    );
    let (status, all) = send(router, &admin, "GET", plain, None).await;
    assert_eq!(status, StatusCode::OK, "{plain}: {all}");
    let items = all["Items"].as_array().expect("items");
    let mut pages = Vec::new();
    for (who, header, id) in [
        ("administrator", &admin, &admin_id),
        ("limited", &limited, &limited_id),
    ] {
        for item in items {
            pages.push((
                format!("{who}: {}", item["Name"].as_str().expect("name")),
                header.clone(),
                format!("/Items/{}?userId={id}", item["Id"].as_str().expect("id")),
            ));
        }
        for (name, list) in [("many fields", many.as_str()), ("no field", plain)] {
            let uri = format!("{list}&userId={id}");
            pages.push((format!("{who}: {name}"), header.clone(), uri));
        }
    }
    pages.push(("API key: many fields".into(), key.clone(), many));
    pages.push(("API key: no field".into(), key, plain.into()));
    pages
}

/// A page makes each of its reads once (gl-2331): the numbers are those of the
/// code before its reads were made into chains, but one lower for a user's
/// lists, whose folders' total and watched counts became one statement
/// (gl-2330). This is SQLite, where most of the chains follow one another. A
/// change that saves or adds a statement changes its number here.
#[tokio::test]
async fn a_page_makes_each_of_its_reads_once() {
    record_statements();
    let harness = boot(&PAGE_FILMS).await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let pages = many_pages(&harness, &router).await;
    let mut counts = Vec::new();
    for (name, header, uri) in &pages {
        // Warm: the policy and library caches the recorded request finds.
        let (status, warm) = send(&router, header, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{name}: {warm}");
        clear_statements(PAGE_SPAN);
        let (status, body) = send(&router, header, "GET", uri, None)
            .instrument(tracing::info_span!(PAGE_SPAN))
            .await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        assert_eq!(body, warm, "{name} answers as the warm request");
        let statements = statements_in(PAGE_SPAN);
        println!("{name}: {statements:#?}");
        counts.push((name.as_str(), statements.len()));
    }
    let expected = [
        ("administrator: Season 1", 20),
        ("administrator: Show S01E01", 19),
        ("administrator: Heat", 18),
        ("administrator: Ronin (1998)", 19),
        ("administrator: Show", 16),
        ("administrator: many fields", 34),
        ("administrator: no field", 13),
        ("limited: Season 1", 20),
        ("limited: Show S01E01", 19),
        ("limited: Heat", 19),
        ("limited: Ronin (1998)", 19),
        ("limited: Show", 16),
        ("limited: many fields", 35),
        ("limited: no field", 13),
        ("API key: many fields", 19),
        ("API key: no field", 5),
    ];
    assert_eq!(counts, expected);
}

/// No read of a page holds a connection while it waits for another read, so a
/// page cannot wait for itself, nor pages for each other. On a pool of one
/// reader, and of two, many pages at once answer, each as it does alone.
#[tokio::test]
async fn pages_at_once_on_a_small_pool_answer_as_each_does_alone() {
    for readers in [1, 2] {
        let harness = boot_with_readers(&PAGE_FILMS, Some(readers)).await;
        let router = ferrofin_api::create_router(harness.wired.state.clone());
        let pages = many_pages(&harness, &router).await;
        let ask = |(_, header, uri): &(String, String, String)| {
            let (router, header, uri) = (router.clone(), header.clone(), uri.clone());
            async move { send(&router, &header, "GET", &uri, None).await }
        };
        let mut alone = Vec::new();
        for page in &pages {
            alone.push(ask(page).await);
        }
        let at_once = futures_util::future::join_all((0..5).flat_map(|_| pages.iter().map(ask)));
        let answers = tokio::time::timeout(std::time::Duration::from_secs(60), at_once)
            .await
            .unwrap_or_else(|_| panic!("the pages wait for each other on {readers} readers"));
        for (n, answer) in answers.iter().enumerate() {
            let n = n % pages.len();
            let name = &pages[n].0;
            assert_eq!(alone[n].0, StatusCode::OK, "{name}: {}", alone[n].1);
            assert_eq!(answer, &alone[n], "{name} on {readers} readers");
        }
    }
}

/// Sets the member `edit.0` of item `id`'s DTO to `edit.1` through
/// `POST /Items/{id}`, as the administrator `admin`.
async fn edit_item(
    router: &axum::Router,
    admin: &str,
    admin_id: &str,
    id: &str,
    edit: (&str, serde_json::Value),
) {
    let (status, mut dto) = send(
        router,
        admin,
        "GET",
        &format!("/Users/{admin_id}/Items/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{id}: {dto}");
    dto[edit.0] = edit.1;
    let (status, body) = send(router, admin, "POST", &format!("/Items/{id}"), Some(dto)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{id} updated: {body}");
}

/// What a plugin hides of a show is hidden from that user on every screen until
/// they watched it. It costs a page no read of its own, or as many for one item
/// as for two where the page has no watched state; and an editor that loaded
/// the item does not store what it was shown.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hidden_details_cost_a_page_no_read_and_are_not_saved() {
    use ferrofin_traits::page_rules::{HiddenDetails, HiddenItems, PageRules};
    record_statements();
    let harness = boot(&["Heat (1995)/Heat (1995).mkv"]).await;
    let second = std::path::Path::new(&harness.movies_dir)
        .with_file_name("shows/Show (2008) [tmdbid-1396] [tvdbid-81189]/Season 01/Show S01E02.mkv");
    std::fs::create_dir_all(second.parent().expect("season dir")).expect("season dir");
    std::fs::write(&second, [0u8; 1024]).expect("episode file");
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (admin, admin_id) = sign_in_and_scan(&harness, &router).await;
    let series = scan_a_show(&harness, &router, &admin, &admin_id).await;
    let limit = ("EnableLiveTvAccess", serde_json::json!(false));
    let (ben, ben_id) = limited_user(&router, &admin, "ben", limit).await;
    let get = async |auth: &str, uri: &str| {
        let (status, body) = send(&router, auth, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    };
    let episodes = get(
        &admin,
        &format!("/Shows/{series}/Episodes?userId={admin_id}"),
    )
    .await;
    let ids = [0, 1].map(|at| episodes["Items"][at]["Id"].as_str().expect("id").to_owned());
    let season = episodes["Items"][0]["SeasonId"]
        .as_str()
        .expect("its season");
    let drowning = ("Name", serde_json::json!("The Drowning"));
    edit_item(&router, &admin, &admin_id, season, drowning).await;
    for id in &ids {
        for (field, text) in [
            ("Name", serde_json::json!("Sour Secret")),
            ("OriginalTitle", serde_json::json!("Hemlig")),
            ("ForcedSortName", serde_json::json!("secret")),
            ("Overview", serde_json::json!("The butler did it.")),
            ("Taglines", serde_json::json!(["Who did it?"])),
        ] {
            edit_item(&router, &admin, &admin_id, id, (field, text)).await;
        }
    }

    let items = |kinds: &str| {
        format!(
            "/Items?recursive=true&includeItemTypes={kinds}&sortBy=SortName&fields=Overview,Taglines"
        )
    };
    let statements = async |uri: &str| {
        let uri = format!("{uri}&userId={admin_id}");
        get(&admin, &uri).await;
        clear_statements(HIDDEN_SPAN);
        let (status, body) = send(&router, &admin, "GET", &uri, None)
            .instrument(tracing::info_span!(HIDDEN_SPAN))
            .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        // A page makes some of its reads at once.
        let mut statements = statements_in(HIDDEN_SPAN);
        statements.sort();
        statements
    };
    let film = items("Movie");
    let pages = [
        items("Movie,Season,Episode"),
        film.clone(),
        format!("{}&enableUserData=false&limit=2", items("Episode")),
        format!("{}&enableUserData=false&limit=1", items("Episode")),
    ];
    let mut before = Vec::new();
    for uri in &pages {
        before.push(statements(uri).await);
    }

    let rules = harness.wired.state.page_rules.clone().expect("wired");
    let installed = harness
        .wired
        .state
        .plugins
        .list_plugins()
        .await
        .expect("plugins");
    let plugin = installed
        .iter()
        .find(|plugin| plugin.enabled)
        .expect("one that is on")
        .id;
    rules.add_plugin(plugin, PageRules::default(), std::sync::Arc::new(|| true));
    let movie = get(&admin, &format!("{film}&userId={admin_id}")).await;
    let movie = movie["Items"][0]["Id"]
        .as_str()
        .expect("the film")
        .parse()
        .expect("id");
    let all = HiddenDetails {
        title: true,
        description: true,
        cast: true,
        chapters: true,
        images: true,
    };
    let hidden = HiddenItems::from([(series.parse().expect("id"), all), (movie, all)]);
    rules.set_hidden_items(plugin, admin_id.parse().expect("id"), hidden);

    let mut after = Vec::new();
    for uri in &pages {
        after.push(statements(uri).await);
    }
    assert_eq!(after[0], before[0], "nothing more is read");
    assert_eq!(after[1], before[1]);
    let more = |at: usize| after[at].len() - before[at].len();
    assert_eq!(more(2), more(3), "{:#?}\n{:#?}", after[2], before[2]);

    // Every screen, as whom it is hidden from and as somebody else.
    let listed = |body: &serde_json::Value, id: &str| {
        let items = body["Items"].as_array().or(body.as_array()).cloned();
        let items = items.unwrap_or_else(|| vec![body.clone()]);
        let dto = items.into_iter().find(|dto| dto["Id"] == id);
        dto.unwrap_or_else(|| panic!("{id} is listed: {body}"))
    };
    let played = async |method: &str, id: &str| {
        for (auth, user) in [(&admin, &admin_id), (&ben, &ben_id)] {
            let uri = format!("/UserPlayedItems/{id}?userId={user}");
            let (status, body) = send(&router, auth, method, &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
    };
    played("POST", &ids[0]).await;
    let screens = [
        format!("/Items/{}?a=b", ids[1]),
        items("Episode"),
        format!("/Shows/{series}/Episodes?a=b"),
        "/Shows/NextUp?a=b".to_owned(),
        "/Items/Latest?groupItems=false".to_owned(),
        "/UserItems/Resume?a=b".to_owned(),
    ];
    for screen in &screens {
        if screen.contains("Resume") {
            for (auth, user) in [(&admin, &admin_id), (&ben, &ben_id)] {
                let uri = format!("/UserItems/{}/UserData?userId={user}", ids[1]);
                let half = serde_json::json!({ "PlaybackPositionTicks": 6_000_000_000_i64 });
                let (status, body) = send(&router, auth, "POST", &uri, Some(half)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
        }
        let to_admin = get(&admin, &format!("{screen}&userId={admin_id}")).await;
        let to_admin = listed(&to_admin, &ids[1]);
        assert_eq!(to_admin["Name"], "Episode 2", "{screen}");
        assert_eq!(to_admin.get("Overview"), None, "{screen}");
        let to_ben = get(&ben, &format!("{screen}&userId={ben_id}")).await;
        assert_eq!(listed(&to_ben, &ids[1])["Name"], "Sour Secret", "{screen}");
    }
    // The first is watched, until it is marked as not; the season, once both are.
    let first = format!("/Items/{}?userId={admin_id}", ids[0]);
    let of_season = format!("/Items/{season}?userId={admin_id}");
    assert_eq!(get(&admin, &first).await["Name"], "Sour Secret");
    assert_eq!(get(&admin, &of_season).await["Name"], "Season 1");
    played("POST", &ids[1]).await;
    assert_eq!(get(&admin, &of_season).await["Name"], "The Drowning");
    played("DELETE", &ids[0]).await;
    assert_eq!(get(&admin, &of_season).await["Name"], "Season 1");
    assert_eq!(get(&admin, &first).await["Name"], "Episode 1");

    // Loaded for whom it is hidden from, and saved by them and by a tool.
    let (status, _) = send(&router, &admin, "POST", "/Auth/Keys?app=tool", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let keys = get(&admin, "/Auth/Keys").await;
    let key = keys["Items"][0]["AccessToken"].as_str().expect("the key");
    let tool = format!(r#"MediaBrowser Token="{key}""#);
    let of_ben = format!("/Items/{}?userId={ben_id}", ids[0]);
    let texts = |dto: &serde_json::Value| {
        [
            "Name",
            "OriginalTitle",
            "SortName",
            "ForcedSortName",
            "Overview",
            "Taglines",
        ]
        .map(|field| dto[field].clone())
    };
    let stored = texts(&get(&ben, &of_ben).await);
    let save = async |auth: &str, dto: &serde_json::Value| {
        let uri = format!("/Items/{}", ids[0]);
        let (status, body) = send(&router, auth, "POST", &uri, Some(dto.clone())).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        texts(&get(&ben, &of_ben).await)
    };
    let mut loaded = get(&admin, &first).await;
    assert_eq!(loaded["Name"], "Episode 1");
    for auth in [&admin, &tool] {
        assert_eq!(save(auth, &loaded).await, stored);
    }
    loaded["Name"] = "Sweet Secret".into();
    assert_eq!(save(&admin, &loaded).await[0], "Sweet Secret");
}

/// The title, cast and chapter names a plugin hides are in no answer the user it
/// hides them from gets: not by a search, in a file's name or what someone else
/// is playing. What plays stays playable, and the one playing it sees it.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hidden_details_are_in_no_answer() {
    use ferrofin_traits::page_rules::{HiddenDetails, HiddenItems, PageRules};
    const SECRETS: [&str; 5] = ["Sour Secret", "Hemlig", "Ada Actor", "Butler", "Heat"];
    let harness = boot(&[
        "Heat (1995)/Heat (1995).mkv",
        "Heat (1995)/Heat (1995) - 4k.mkv",
        "Heat (1995)/trailers/Heat teaser.mkv",
        "Ronin (1998)/Ronin (1998).mkv",
    ])
    .await;
    let season_dir = std::path::Path::new(&harness.movies_dir)
        .with_file_name("shows/Show (2008) [tmdbid-1396] [tvdbid-81189]/Season 01");
    std::fs::create_dir_all(season_dir.join("extras")).expect("season dir");
    std::fs::create_dir_all(season_dir.join("../extras")).expect("extras dir");
    for file in [
        "Show S01E02 Sour Secret.mkv",
        "Show S01E02 Sour Secret-thumb.jpg",
        "extras/After Sour Secret.mkv",
        "../extras/Before Sour Secret.mkv",
    ] {
        std::fs::write(season_dir.join(file), [0u8; 1024]).expect("episode file");
    }
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (admin, admin_id) = sign_in_and_scan(&harness, &router).await;
    let series = scan_a_show(&harness, &router, &admin, &admin_id).await;
    let limit = ("EnableLiveTvAccess", serde_json::json!(false));
    let (ben, ben_id) = limited_user(&router, &admin, "ben", limit).await;
    let get = async |auth: &str, uri: &str| {
        let (status, body) = send(&router, auth, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    };
    let post = async |auth: &str, uri: &str, body: serde_json::Value| {
        let (status, body) = send(&router, auth, "POST", uri, Some(body)).await;
        assert!(status.is_success(), "{uri}: {status} {body}");
        body
    };
    let id_of = |dto: &serde_json::Value| dto["Id"].as_str().expect("id").to_owned();
    let episodes = format!("/Shows/{series}/Episodes?userId={admin_id}");
    let episode = get(&admin, &episodes).await["Items"][1].clone();
    let season = episode["SeasonId"].as_str().expect("season").to_owned();
    let episode = id_of(&episode);
    let movies =
        format!("/Items?userId={admin_id}&recursive=true&includeItemTypes=Movie&sortBy=SortName");
    let movies = get(&admin, &movies).await;
    let [heat, ronin] = [0, 1].map(|at| id_of(&movies["Items"][at]));
    for (id, field, text) in [
        (&episode, "Name", serde_json::json!("Sour Secret")),
        (&episode, "OriginalTitle", serde_json::json!("Hemlig")),
        (
            &episode,
            "People",
            serde_json::json!([{ "Name": "Ada Actor", "Type": "Actor", "Role": "The cook" }]),
        ),
        (&heat, "Genres", serde_json::json!(["Crime"])),
        (&ronin, "Genres", serde_json::json!(["Crime"])),
        (&ronin, "Name", serde_json::json!("Ronin goes Sour")),
    ] {
        edit_item(&router, &admin, &admin_id, id, (field, text)).await;
    }
    let item: uuid::Uuid = episode.parse().expect("id");
    let streams = [
        (MediaStreamType::Video, "Sour Secret 1080p"),
        (MediaStreamType::Audio, "Sour Secret 1080p"),
        (MediaStreamType::Subtitle, "Sour Secret (full)"),
        (MediaStreamType::Subtitle, "Signs"),
    ];
    let streams = (0..).zip(streams).map(|(index, (kind, title))| {
        let subtitle = kind == MediaStreamType::Subtitle;
        MediaStreamInfoEntity {
            item_id: ferrofin_db::store::guid_to_db(item),
            stream_index: index,
            stream_type: kind.json_value(),
            codec: subtitle.then(|| "subrip".to_owned()),
            title: Some(title.to_owned()),
            ..MediaStreamInfoEntity::default()
        }
    });
    ferrofin_core::FerrofinMediaStreamRepository::new(harness.db.clone())
        .save_media_streams(item, &streams.collect::<Vec<_>>())
        .await
        .expect("titled streams");
    // An HLS playlist names the subtitles.
    let playlist = format!(
        "/Videos/{episode}/master.m3u8?mediaSourceId={episode}&videoCodec=h264&audioCodec=aac\
         &enableSubtitlesInManifest=true"
    );
    let subtitle_names = async || -> Vec<String> {
        let request = Request::get(&playlist).header(header::AUTHORIZATION, &admin);
        let request = request.body(Body::empty()).expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{playlist}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        let text = String::from_utf8(bytes.expect("read body").to_vec()).expect("text");
        let names = text.split("NAME=\"").skip(1);
        names
            .map(|rest| rest.split('"').next().expect("a name").to_owned())
            .collect()
    };
    assert_eq!(
        subtitle_names().await,
        [
            "Sour Secret (full) - Undefined - SUBRIP",
            "Signs - Undefined - SUBRIP"
        ]
    );
    let chapters = [(0, "The Butler Did It"), (1, "Butler's Song")];
    let chapters = chapters.map(|(chapter_index, name)| ChapterEntity {
        item_id: ferrofin_db::store::guid_to_db(item),
        chapter_index,
        image_date_modified: None,
        image_path: None,
        name: Some(name.to_owned()),
        start_position_ticks: chapter_index * 600_000_000,
    });
    ferrofin_core::FerrofinChapterRepository::new(harness.db.clone())
        .save_chapters(item, &chapters)
        .await
        .expect("chapters");
    post(
        &admin,
        &format!("/UserFavoriteItems/{heat}?userId={admin_id}"),
        serde_json::json!({}),
    )
    .await;
    let half = serde_json::json!({ "PlaybackPositionTicks": 6_000_000_000_i64 });
    for id in [&episode, &ronin] {
        let uri = format!("/UserItems/{id}/UserData?userId={admin_id}");
        post(&admin, &uri, half.clone()).await;
    }
    // Ben plays it, and looks at the film.
    let playing = serde_json::json!({
        "ItemId": episode, "MediaSourceId": episode, "PlaySessionId": "ps-1",
        "PositionTicks": 0, "PlayMethod": "DirectPlay", "CanSeek": true,
    });
    post(&ben, "/Sessions/Playing", playing).await;
    let sessions = get(&ben, "/Sessions").await;
    let session = id_of(&sessions[0]);
    post(
        &ben,
        &format!("/Sessions/Viewing?itemId={heat}&sessionId={session}"),
        serde_json::json!({}),
    )
    .await;

    let every =
        "fields=Path,MediaSources,MediaStreams,People,Chapters,OriginalTitle,SortName,Overview";
    let answers = [
        format!("/Items/{episode}?userId={admin_id}"),
        format!("/Items?ids={episode},{heat}&{every}"),
        format!("/Shows/{series}/Episodes?{every}"),
        format!("/Items/{episode}/PlaybackInfo?userId={admin_id}"),
        format!("/Items/{heat}/PlaybackInfo?userId={admin_id}"),
        format!("/Items/{heat}/LocalTrailers?userId={admin_id}"),
        format!("/Items/{season}/SpecialFeatures?userId={admin_id}"),
        format!("/Items/{series}/SpecialFeatures?userId={admin_id}"),
        format!("/Items/{episode}/Images"),
        format!("/Persons?appearsInItemId={episode}"),
        "/Search/Hints?searchTerm=sour".to_owned(),
        format!("/Search/Hints?searchTerm=heat&userId={admin_id}"),
        "/Items?searchTerm=sour&recursive=true".to_owned(),
        "/Items?searchTerm=heat&recursive=true&includeItemTypes=Movie,Trailer".to_owned(),
        "/UserItems/Resume?searchTerm=sour&limit=2".to_owned(),
        "/Movies/Recommendations".to_owned(),
        "/Sessions".to_owned(),
        "/System/ActivityLog/Entries?hasUserId=true".to_owned(),
        format!("/Intros/Show/{series}/{season}"),
    ];
    let secrets = |body: &serde_json::Value| -> Vec<&str> {
        let body = body.to_string();
        SECRETS
            .into_iter()
            .filter(|secret| body.contains(secret))
            .collect()
    };
    let mut told = std::collections::BTreeSet::new();
    let sources = format!("/Items/{heat}/PlaybackInfo?userId={admin_id}");
    let before = get(&admin, &sources).await;
    let trailers = format!("/Items/{heat}/LocalTrailers?userId={admin_id}");
    let trailer_name = get(&admin, &trailers).await[0]["Name"].clone();
    for uri in &answers {
        let in_it = secrets(&get(&admin, uri).await);
        assert!(
            !in_it.is_empty(),
            "{uri} says none of it in the first place"
        );
        told.extend(in_it);
    }
    assert_eq!(told.len(), SECRETS.len(), "{told:?}");

    let rules = harness.wired.state.page_rules.clone().expect("wired");
    let plugins = harness.wired.state.plugins.list_plugins().await;
    let plugins = plugins.expect("plugins");
    let plugin = plugins.iter().find(|plugin| plugin.enabled);
    let plugin = plugin.expect("one that is on").id;
    rules.add_plugin(plugin, PageRules::default(), Arc::new(|| true));
    let all = HiddenDetails {
        title: true,
        description: true,
        cast: true,
        chapters: true,
        images: true,
    };
    let hidden = [&series, &heat].map(|id| (id.parse().expect("id"), all));
    let admin_user = admin_id.parse().expect("id");
    rules.set_hidden_items(plugin, admin_user, HiddenItems::from(hidden));
    let mut leaks = Vec::new();
    for uri in &answers {
        let body = get(&admin, uri).await;
        leaks.extend(secrets(&body).into_iter().map(|secret| (uri, secret)));
    }
    assert!(leaks.is_empty(), "{leaks:#?}");

    // What a search leaves out is not counted either, and leaves no hole.
    let found = |body: &serde_json::Value, list: &str| {
        let items = body[list].as_array().expect("a list");
        let names = items
            .iter()
            .map(|item| item["Name"].as_str().expect("name").to_owned());
        (body["TotalRecordCount"].as_i64(), names.collect::<Vec<_>>())
    };
    let ronin_alone = (Some(1), vec!["Ronin goes Sour".to_owned()]);
    for (uri, list) in [
        ("/Items?searchTerm=sour&recursive=true", "Items"),
        ("/Items?searchTerm=sour&recursive=true&limit=1", "Items"),
        ("/UserItems/Resume?searchTerm=sour&limit=1", "Items"),
        ("/Search/Hints?searchTerm=sour", "SearchHints"),
    ] {
        assert_eq!(found(&get(&admin, uri).await, list), ronin_alone, "{uri}");
    }
    let second = get(&admin, "/UserItems/Resume?searchTerm=sour&startIndex=1").await;
    assert_eq!(found(&second, "Items"), (Some(1), Vec::new()));
    // The versions are still told apart, and played by what they were.
    let after = get(&admin, &sources).await;
    let of = |body: &serde_json::Value, field: &str| -> Vec<serde_json::Value> {
        let sources = body["MediaSources"].as_array().expect("sources");
        sources.iter().map(|source| source[field].clone()).collect()
    };
    for field in ["Id", "Container", "Protocol", "SupportsDirectPlay", "ETag"] {
        assert_eq!(of(&after, field), of(&before, field), "{field}");
    }
    assert_eq!(of(&after, "Name"), ["Version 1", "Version 2"]);
    assert_eq!(
        subtitle_names().await,
        ["Undefined - SUBRIP", "Signs - Undefined - SUBRIP"]
    );
    // Each sees the same session by their own rules.
    let as_admin = get(&admin, "/Sessions").await.to_string();
    assert!(as_admin.contains(r#""Name":"Episode 2""#), "{as_admin}");
    assert!(as_admin.contains(r#""Name":"Movie""#), "{as_admin}");
    let as_ben = secrets(&get(&ben, "/Sessions").await);
    assert_eq!(as_ben, ["Sour Secret", "Hemlig", "Butler", "Heat"]);
    let log = get(&admin, "/System/ActivityLog/Entries?hasUserId=true").await;
    assert!(log.to_string().contains("Episode 2"), "{log}");
    let of_ben = format!("/Items/{episode}?userId={ben_id}");
    assert_eq!(get(&ben, &of_ben).await["Name"], "Sour Secret");

    // An editor that was shown no cast and "Trailer" keeps both as they were.
    let trailer = get(&admin, &trailers).await[0].clone();
    assert_eq!(trailer["Name"], "Trailer");
    for shown in [
        &get(&admin, &format!("/Items/{episode}?userId={admin_id}")).await,
        &trailer,
    ] {
        post(&admin, &format!("/Items/{}", id_of(shown)), shown.clone()).await;
    }
    rules.set_hidden_items(plugin, admin_user, HiddenItems::new());
    let people = get(&admin, &format!("/Persons?appearsInItemId={episode}")).await;
    assert_eq!(people["Items"][0]["Name"], "Ada Actor");
    assert_eq!(get(&admin, &trailers).await[0]["Name"], trailer_name);
    // Watched, nothing of it is hidden; its film's trailer neither.
    rules.set_hidden_items(plugin, admin_user, HiddenItems::from(hidden));
    for id in [&series, &heat] {
        post(
            &admin,
            &format!("/UserPlayedItems/{id}?userId={admin_id}"),
            serde_json::json!({}),
        )
        .await;
    }
    // Those two lists are of what is not watched.
    let lists = ["/Movies", "/UserItems/Resume"];
    let others = answers.iter();
    for uri in others.filter(|uri| !lists.iter().any(|list| uri.starts_with(list))) {
        assert!(!secrets(&get(&admin, uri).await).is_empty(), "{uri}");
    }
}

/// Every picture tag in `answer`. `of_tags`: whether it is the value of a
/// member that holds them.
fn picture_tags(answer: &serde_json::Value, of_tags: bool) -> std::collections::BTreeSet<String> {
    match answer {
        serde_json::Value::String(tag) if of_tags => [tag.clone()].into(),
        serde_json::Value::Array(all) => all
            .iter()
            .flat_map(|one| picture_tags(one, of_tags))
            .collect(),
        serde_json::Value::Object(members) => members
            .iter()
            .flat_map(|(name, one)| picture_tags(one, of_tags || name.contains("ImageTag")))
            .collect(),
        _ => std::collections::BTreeSet::new(),
    }
}

/// The pictures a plugin hides are blurred for the user it hides them from,
/// whichever answer they come from, until that user watched the item; everybody
/// else gets them as they are, and the series' own stay as they are.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hidden_pictures_are_blurred_until_the_item_is_watched() {
    use ferrofin_traits::page_rules::{HiddenDetails, HiddenItems, PageRules, hide_image};
    let harness = boot(&["Heat (1995)/Heat (1995).mkv"]).await;
    let movies = std::path::Path::new(&harness.movies_dir);
    let show = movies.with_file_name("shows/Show (2008) [tmdbid-1396] [tvdbid-81189]");
    std::fs::create_dir_all(show.join("Season 01")).expect("season dir");
    // Stripes, which are one grey when blurred.
    let stripes = image::RgbImage::from_fn(600, 400, |x, _| {
        image::Rgb([if x / 4 % 2 == 0 { 0 } else { 255 }; 3])
    });
    let of_chapter = movies.with_file_name("chapter.png");
    for file in [
        &movies.join("Heat (1995)/poster.png"),
        &movies.join("Heat (1995)/backdrop.png"),
        &show.join("poster.png"),
        &show.join("backdrop.png"),
        &show.join("season01-poster.png"),
        &show.join("Season 01/Show S01E01-thumb.png"),
        &of_chapter,
    ] {
        stripes.save(file).expect("picture");
    }
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (admin, admin_id) = sign_in_and_scan(&harness, &router).await;
    let series = scan_a_show(&harness, &router, &admin, &admin_id).await;
    let limit = ("EnableLiveTvAccess", serde_json::json!(false));
    let (ben, _) = limited_user(&router, &admin, "ben", limit).await;
    let get = async |auth: &str, uri: &str| {
        let (status, body) = send(&router, auth, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    };
    let first_id = async |uri: &str| {
        let found = get(&admin, uri).await;
        found["Items"][0]["Id"].as_str().expect("an id").to_owned()
    };
    let heat = first_id("/Items?recursive=true&includeItemTypes=Movie").await;
    let episode = first_id(&format!("/Shows/{series}/Episodes")).await;

    let item = ferrofin_db::store::guid_to_db(episode.parse().expect("id"));
    ferrofin_core::FerrofinChapterRepository::new(harness.db.clone())
        .save_chapters(
            episode.parse().expect("id"),
            &[ChapterEntity {
                item_id: item.clone(),
                chapter_index: 0,
                image_date_modified: Some(chrono::Utc::now()),
                image_path: Some(of_chapter.to_string_lossy().into_owned()),
                name: Some("Opening".to_owned()),
                start_position_ticks: 0,
            }],
        )
        .await
        .expect("chapters");
    let streams = [MediaStreamType::Video, MediaStreamType::Audio];
    let streams = (0..)
        .zip(streams)
        .map(|(index, kind)| MediaStreamInfoEntity {
            item_id: item.clone(),
            stream_index: index,
            stream_type: kind.json_value(),
            ..MediaStreamInfoEntity::default()
        });
    ferrofin_core::FerrofinMediaStreamRepository::new(harness.db.clone())
        .save_media_streams(episode.parse().expect("id"), &streams.collect::<Vec<_>>())
        .await
        .expect("streams");
    sql::query(
        r#"INSERT INTO "TrickplayInfos" ("ItemId", "Width", "Bandwidth", "Height", "Interval",
           "ThumbnailCount", "TileHeight", "TileWidth") VALUES (?1, 320, 1000, 180, 10000, 9, 10, 10)"#,
    )
    .bind(&item)
    .execute(harness.db.writer())
    .await
    .expect("seek bar pictures");
    // One without a length would be taken for a live stream.
    sql::query(r#"UPDATE "BaseItems" SET "RunTimeTicks" = 900000000 WHERE "Id" = ?1"#)
        .bind(&item)
        .execute(harness.db.writer())
        .await
        .expect("a length");
    let playing = serde_json::json!({
        "ItemId": episode, "MediaSourceId": episode, "PlaySessionId": "ps-1",
        "PositionTicks": 0, "PlayMethod": "DirectPlay", "CanSeek": true,
    });
    let (status, body) = send(&router, &ben, "POST", "/Sessions/Playing", Some(playing)).await;
    assert!(status.is_success(), "{status} {body}");

    let item_page = format!("/Items?ids={episode},{heat}&fields=Chapters,MediaSources,Trickplay");
    let answers = [
        item_page.clone(),
        format!("/Items/{episode}"),
        format!("/Shows/{series}/Seasons"),
        format!("/Shows/{series}/Episodes"),
        format!("/Items/{heat}/Images"),
        "/Items/Latest".to_owned(),
        "/Search/Hints?searchTerm=heat".to_owned(),
        "/Search/Hints?searchTerm=show&includeItemTypes=Episode".to_owned(),
        "/Sessions".to_owned(),
    ];
    let tags = async |auth: &str| {
        let mut tags = Vec::new();
        for uri in &answers {
            tags.push((uri.clone(), picture_tags(&get(auth, uri).await, false)));
        }
        tags
    };
    let of_series = picture_tags(&get(&admin, &format!("/Items/{series}")).await, false);
    assert_eq!(of_series.len(), 2, "{of_series:?}");
    let shown = tags(&admin).await;
    for (uri, tags) in &shown {
        assert!(tags.iter().any(|tag| !of_series.contains(tag)), "{uri}");
    }
    let bens = tags(&ben).await;
    // In the page of the episode, and in its HLS playlist.
    let seek_bar = async || {
        let page = get(&admin, &item_page).await;
        let of_page = page["Items"].as_array().expect("items").iter();
        let of_page = of_page.filter_map(|item| item["Trickplay"].as_object());
        let uri = format!(
            "/Videos/{episode}/master.m3u8?mediaSourceId={episode}&videoCodec=h264&audioCodec=aac"
        );
        let request = Request::get(&uri).header(header::AUTHORIZATION, &admin);
        let request = request.body(Body::empty()).expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        let playlist = String::from_utf8(bytes.expect("read body").to_vec()).expect("text");
        (
            of_page.map(serde_json::Map::len).sum::<usize>(),
            playlist.contains("EXT-X-IMAGE-STREAM-INF"),
        )
    };
    assert_eq!(seek_bar().await, (1, true));

    let rules = harness.wired.state.page_rules.clone().expect("wired");
    let plugins = harness.wired.state.plugins.list_plugins().await;
    let plugins = plugins.expect("plugins");
    let plugin = plugins.iter().find(|plugin| plugin.enabled);
    let plugin = plugin.expect("one that is on").id;
    rules.add_plugin(plugin, PageRules::default(), Arc::new(|| true));
    let images = HiddenDetails {
        images: true,
        ..HiddenDetails::default()
    };
    let hidden = [&series, &heat].map(|id| (id.parse().expect("id"), images));
    let admin_user = admin_id.parse().expect("id");
    rules.set_hidden_items(plugin, admin_user, HiddenItems::from(hidden));

    let blurred = |tag: &String| {
        let mut tag = tag.clone();
        if !of_series.contains(&tag) {
            hide_image(&mut tag);
        }
        tag
    };
    for ((uri, tags), (_, shown)) in tags(&admin).await.iter().zip(&shown) {
        assert_eq!(*tags, shown.iter().map(blurred).collect(), "{uri}");
    }
    assert_eq!(tags(&ben).await, bens, "nothing is hidden from Ben");
    assert_eq!(seek_bar().await, (0, false));

    // What those tags are answered with, the blurred one asked for first and
    // last.
    let contrast = async |uri: String| {
        let request = Request::get(&uri).body(Body::empty()).expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        let picture = image::load_from_memory(&bytes.expect("read body")).expect("a picture");
        let picture = picture.to_luma8();
        let middle = (200..400).map(|x| picture[(x * picture.width() / 600, 100)].0[0]);
        let (least, most) = middle.fold((255, 0), |(a, b), v| (a.min(v), b.max(v)));
        ((picture.width(), picture.height()), most - least)
    };
    let page = get(&ben, &item_page).await;
    let of = |id: &str| {
        let mut items = page["Items"].as_array().expect("items").iter();
        items.find(|item| item["Id"] == id).expect("the item")
    };
    for (picture, tag) in [
        (
            format!("{heat}/Images/Primary"),
            &of(&heat)["ImageTags"]["Primary"],
        ),
        (
            format!("{heat}/Images/Backdrop/0"),
            &of(&heat)["BackdropImageTags"][0],
        ),
        (
            format!("{episode}/Images/Chapter/0"),
            &of(&episode)["Chapters"][0]["ImageTag"],
        ),
    ] {
        let tag = tag.as_str().expect("a tag").to_owned();
        for (query, size) in [("", (600, 400)), ("&maxWidth=300", (300, 200))] {
            for (tag, is_blurred) in [
                (blurred(&tag), true),
                (tag.clone(), false),
                (blurred(&tag), true),
            ] {
                let uri = format!("/Items/{picture}?tag={tag}{query}");
                let (drawn, contrast) = contrast(uri.clone()).await;
                assert_eq!(drawn, size, "{uri}");
                assert!(
                    if is_blurred {
                        contrast < 40
                    } else {
                        contrast > 150
                    },
                    "{uri}: {contrast}"
                );
            }
        }
    }

    for id in [&series, &heat] {
        let uri = format!("/UserPlayedItems/{id}");
        let (status, body) = send(&router, &admin, "POST", &uri, None).await;
        assert!(status.is_success(), "{uri}: {status} {body}");
    }
    for (now, shown) in tags(&admin).await.iter().zip(&shown) {
        // That one lists only what is not watched.
        if now.0 != "/Items/Latest" {
            assert_eq!(now, shown, "watched, they show");
        }
    }
    assert_eq!(seek_bar().await, (1, true));
}

/// The badges a plugin puts on an item are on its poster for every user, in every
/// answer and on top of a hidden picture, and its file stays as it is. Without
/// them, or with the plugin off, everything is as before.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one library scan for every step of a badge's life
async fn badges_are_drawn_on_the_poster_for_every_user() {
    use ferrofin_traits::page_rules::{
        Badge, BadgeCorner, BadgedItems, HiddenDetails, HiddenItems, PageRules, hide_image,
    };
    let harness = boot(&["Heat (1995)/Heat (1995).mkv"]).await;
    let folder = std::path::Path::new(&harness.movies_dir).join("Heat (1995)");
    let grey = image::RgbImage::from_pixel(400, 600, image::Rgb([128; 3]));
    for name in ["poster.png", "backdrop.png"] {
        grey.save(folder.join(name)).expect("picture");
    }
    let file = std::fs::read(folder.join("poster.png")).expect("the poster");
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (admin, admin_id) = sign_in_and_scan(&harness, &router).await;
    let any = ("EnableLiveTvAccess", false.into());
    let (ben, _) = limited_user(&router, &admin, "ben", any).await;
    let get = async |auth: &str, uri: &str| {
        let (status, body) = send(&router, auth, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    };
    let found = get(&admin, "/Items?recursive=true&includeItemTypes=Movie").await;
    let heat = found["Items"][0]["Id"].as_str().expect("an id").to_owned();
    // The poster's tag in every answer, which is the same in all of them.
    let poster = async |auth: &str| {
        let item = get(auth, &format!("/Items/{heat}")).await;
        let listed = get(auth, "/Items?recursive=true&includeItemTypes=Movie").await;
        let latest = get(auth, "/Items/Latest").await;
        let hints = get(auth, "/Search/Hints?searchTerm=heat").await;
        let tag = &item["ImageTags"]["Primary"];
        assert_eq!(&listed["Items"][0]["ImageTags"]["Primary"], tag);
        assert_eq!(&latest[0]["ImageTags"]["Primary"], tag);
        assert_eq!(&hints["SearchHints"][0]["PrimaryImageTag"], tag);
        let backdrop = item["BackdropImageTags"][0].as_str().expect("a tag");
        assert!(!backdrop.contains("-badges-"), "{backdrop}");
        tag.as_str().expect("a tag").to_owned()
    };
    let answer = async |picture: &str, tag: &str| {
        let uri = format!("/Items/{heat}/Images/{picture}?tag={tag}");
        let request = Request::get(&uri).body(Body::empty()).expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        response
    };
    // Whether a client may keep the poster under `tag` for good.
    let is_kept = async |tag: &str| {
        let response = answer("Primary", tag).await;
        response.headers()["cache-control"] == "public, max-age=31536000, immutable"
    };
    let picture = async |picture: &str, tag: &str| {
        let response = answer(picture, tag).await;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        bytes.expect("read body").to_vec()
    };

    let plain = poster(&admin).await;
    let rules = harness.wired.state.page_rules.clone().expect("wired");
    let plugins = &harness.wired.state.plugins;
    let plugin = plugins.list_plugins().await.expect("plugins");
    let plugin = plugin.iter().find(|plugin| plugin.enabled).expect("one").id;
    rules.add_plugin(plugin, PageRules::default(), Arc::new(|| true));
    let id = heat.parse().expect("id");
    let badges = |text: &str| {
        let (text, corner) = (text.to_owned(), BadgeCorner::TopLeft);
        BadgedItems::from([(id, [Badge { text, corner }].into())])
    };
    rules.set_badges(plugin, badges("4K"));
    let with_4k = poster(&admin).await;
    assert!(
        with_4k.starts_with(&format!("{plain}-badges-")),
        "{with_4k}"
    );
    assert_eq!(poster(&ben).await, with_4k, "the same for everybody");

    let drawn = picture("Primary", &with_4k).await;
    let pixels = image::load_from_memory(&drawn)
        .expect("a picture")
        .to_luma8();
    assert_eq!(pixels.dimensions(), (400, 600));
    let has = |wanted: fn(u8) -> bool| pixels.pixels().any(|pixel| wanted(pixel.0[0]));
    assert!(has(|grey| grey > 245) && has(|grey| grey < 60), "no badge");
    assert!(picture("Primary", &plain).await == file, "not the file");
    // A tag says that there are badges, not which, and no backdrop has any.
    let made_up = format!("{plain}-badges-00000000");
    assert!(picture("Primary", &made_up).await == drawn);
    assert!(picture("Backdrop/0", &made_up).await == file);
    rules.set_badges(plugin, badges("HDR"));
    let with_hdr = poster(&admin).await;
    assert_ne!(with_hdr, with_4k);
    assert!(picture("Primary", &with_hdr).await != drawn);
    // An older tag gets what the item has now, and is not kept: the badges it
    // stands for can come back.
    assert!(is_kept(&with_hdr).await && !is_kept(&with_4k).await);

    // Blurred first: what is written on it can still be read.
    let images = HiddenDetails {
        images: true,
        ..HiddenDetails::default()
    };
    let admin_user = admin_id.parse().expect("id");
    rules.set_hidden_items(plugin, admin_user, HiddenItems::from([(id, images)]));
    let mut hidden = with_hdr.clone();
    hide_image(&mut hidden);
    assert_eq!(poster(&admin).await, hidden);
    assert_eq!(poster(&ben).await, with_hdr);
    assert!(is_kept(&hidden).await);
    let on_blurred = image::load_from_memory(&picture("Primary", &hidden).await);
    let on_blurred = on_blurred.expect("a picture").to_luma8();
    assert!(on_blurred.pixels().any(|pixel| pixel.0[0] > 245));
    rules.set_hidden_items(plugin, admin_user, HiddenItems::new());

    plugins.disable_plugin(plugin).await.expect("disabled");
    assert_eq!(poster(&admin).await, plain);
    plugins.enable_plugin(plugin).await.expect("enabled");
    assert_eq!(poster(&admin).await, with_hdr);
    rules.set_badges(plugin, BadgedItems::new());
    assert_eq!(poster(&ben).await, plain);
    // What a client still has the tag of is the picture without.
    assert!(picture("Primary", &with_hdr).await == file);
    assert!(is_kept(&plain).await && !is_kept(&with_hdr).await);
    let now = std::fs::read(folder.join("poster.png"));
    assert!(now.expect("the poster") == file, "it was changed");
}

/// Creates `name` with the policy member `limit.0` set to `limit.1`, through
/// the admin's `admin` header, and signs it in; returns its authorization
/// header and id.
async fn limited_user(
    router: &axum::Router,
    admin: &str,
    name: &str,
    limit: (&str, serde_json::Value),
) -> (String, String) {
    let (status, created) = send(
        router,
        admin,
        "POST",
        "/Users/New",
        Some(serde_json::json!({ "Name": name, "Password": "limited-pw" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name} created: {created}");
    let user_id = created["Id"].as_str().expect("user id");
    let mut policy = created["Policy"].clone();
    policy[limit.0] = limit.1;
    let (status, body) = send(
        router,
        admin,
        "POST",
        &format!("/Users/{user_id}/Policy"),
        Some(policy),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{name}'s policy: {body}");
    sign_in(router, name, "limited-pw", &format!("rig-{name}")).await
}

/// What a plugin's host functions read the library through, as the composition
/// root wires it.
fn plugin_collaborators(harness: &Harness) -> ferrofin_wasm::capabilities::Collaborators {
    let state = &harness.wired.state;
    ferrofin_wasm::capabilities::Collaborators {
        handle: tokio::runtime::Handle::current(),
        library: Arc::clone(&state.library),
        media_segments: Arc::clone(&state.media_segments),
        plugins: Arc::clone(&state.plugins),
        users: Arc::clone(&state.users),
        user_data: Arc::clone(&state.user_data),
        dto: Arc::clone(&state.dto),
        tv: Arc::clone(&state.tv_series),
        media_streams: Arc::new(ferrofin_core::FerrofinMediaStreamRepository::new(
            harness.db.clone(),
        )),
        lyrics: Arc::clone(&state.lyrics),
        subtitles: Arc::clone(&state.subtitles),
        collections: Arc::clone(&state.collections),
        playlists: Arc::clone(&state.playlists),
        providers: Arc::clone(&state.providers),
        activity: Arc::clone(&state.activity),
        linked_children: Arc::new(ferrofin_core::FerrofinLinkedChildrenService::new(
            harness.db.clone(),
        )),
        similar_items: Arc::clone(&state.similar_items),
        sessions: Arc::clone(&state.sessions),
        images: Arc::clone(state.image_processor.as_ref().expect("an image processor")),
        page_rules: Arc::new(ferrofin_core::page_rules::FerrofinPageRuleStore::new(
            Arc::clone(&state.plugins),
        )),
        extractor: Arc::new(ferrofin_mediaencoding::FfmpegMediaExtractor::new(
            "ffmpeg".to_owned(),
        )),
        analysis: Arc::new(tokio::sync::Semaphore::new(1)),
    }
}

/// Adds `count` movies beside the movie `beside`, each with a provider id and a
/// credit, and played once by the user.
async fn add_movies(db: &Database, beside: uuid::Uuid, user: &str, count: u32) {
    let numbers: Vec<String> = (0..count).map(|n| format!("{n:05}")).collect();
    let numbers = serde_json::json!(numbers).to_string();
    let person = "00000000-2373-4000-8000-00000000000A";
    sql::query(
        r#"INSERT INTO "Peoples" ("Id", "Name", "PersonType") VALUES (?1, 'Al Pacino', 'Actor')"#,
    )
    .bind(person)
    .execute(db.writer())
    .await
    .expect("a person");
    // A credit shows once its person is an item, as a scan makes them.
    sql::query(
        r#"INSERT INTO "BaseItems"
           ("Id", "Type", "Name", "SortName", "CleanName", "PresentationUniqueKey", "IsFolder",
            "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
           VALUES (?1, 'MediaBrowser.Controller.Entities.Person', 'Al Pacino', 'al pacino',
                   'al pacino', 'person-al-pacino', 0, 0, 0, 0, 0, 0, 0)"#,
    )
    .bind(person)
    .execute(db.writer())
    .await
    .expect("a person's item");
    let beside = ferrofin_db::store::guid_to_db(beside);
    // Each row's id is `000<number>-2373-…`; `?2` is the value beside it.
    let rows = [
        (
            r#"INSERT INTO "BaseItems"
               ("Id", "Type", "Name", "SortName", "CleanName", "MediaType", "Path", "ParentId",
                "TopParentId", "PresentationUniqueKey", "IsFolder", "IsInMixedFolder", "IsLocked",
                "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
               SELECT '000' || n.value || '-2373-4000-8000-000000000001', b."Type", 'Film ' || n.value,
                      'film ' || n.value, 'film ' || n.value, b."MediaType", '/movies/' || n.value || '.mkv',
                      b."ParentId", b."TopParentId", 'film-' || n.value, 0, 0, 0, 1, 0, 0, 0
               FROM json_each(?1) AS n, "BaseItems" AS b WHERE b."Id" = ?2"#,
            beside.as_str(),
        ),
        (
            r#"INSERT INTO "BaseItemProviders" ("ItemId", "ProviderId", "ProviderValue")
               SELECT '000' || value || '-2373-4000-8000-000000000001', ?2, value
               FROM json_each(?1)"#,
            "Tmdb",
        ),
        (
            r#"INSERT INTO "PeopleBaseItemMap"
               ("ItemId", "PeopleId", "Role", "SortOrder", "ListOrder")
               SELECT '000' || value || '-2373-4000-8000-000000000001', ?2, 'Vincent', 0, 0
               FROM json_each(?1)"#,
            person,
        ),
        (
            r#"INSERT INTO "UserData"
               ("ItemId", "UserId", "CustomDataKey", "Played", "PlayCount", "IsFavorite",
                "PlaybackPositionTicks")
               SELECT '000' || value || '-2373-4000-8000-000000000001', ?2, value, 1, 1, 0, 0
               FROM json_each(?1)"#,
            user,
        ),
    ];
    for (insert, beside) in rows {
        sql::query(insert)
            .bind(&numbers)
            .bind(beside)
            .execute(db.writer())
            .await
            .expect(insert);
    }
}

/// A plugin that lists a library gets everything about its items in a fixed
/// number of statements, however many they are: a page of 1,000 runs what a
/// page of one does, a read by a list of ids once per 256 of them, and so do
/// the details of 100 items (gl-2373).
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_reads_a_thousand_items_with_the_statements_of_one() {
    use ferrofin_wasm::bindings::types::ItemQuery;
    use ferrofin_wasm::capabilities::{item_details, query_items};
    const COUNT: u32 = 1_000;

    record_statements();
    let harness = boot(&[
        "Heat (1995)/Heat (1995) - 1080p.mkv",
        "Heat (1995)/Heat (1995) - 2160p.mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (auth_header, user_id) = sign_in_and_scan(&harness, &router).await;
    let uri = format!("/Items?userId={user_id}&recursive=true&includeItemTypes=Movie");
    let (status, page) = send(&router, &auth_header, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "movies: {page}");
    let heat: uuid::Uuid = page["Items"][0]["Id"].as_str().unwrap().parse().unwrap();
    save_video_and_audio(&harness.db, &[heat]).await;
    let user = ferrofin_db::store::guid_to_db(user_id.parse().unwrap());
    add_movies(&harness.db, heat, &user, COUNT).await;

    let cx = plugin_collaborators(&harness);
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let movies = |user_id: Option<&str>, limit| {
            let query = ItemQuery {
                kinds: vec!["Movie".to_owned()],
                limit: Some(limit),
                sort_by: Some("SortName".to_owned()),
                ..plugin_query(user_id)
            };
            query_items(&cx, deadline, &query).unwrap().items
        };
        let recorded = |read: &dyn Fn() -> usize, want: usize| {
            read(); // what a first read caches
            clear_statements(PLUGIN_SPAN);
            assert_eq!(
                tracing::info_span!("gl2373_plugin_item_read").in_scope(read),
                want
            );
            let statements = statements_in(PLUGIN_SPAN);
            assert!(!statements.is_empty(), "nothing was recorded");
            statements
        };
        // What each statement reads, and how often one runs.
        let reads = |statements: &[String]| {
            let mut reads: Vec<(String, usize)> = Vec::new();
            for statement in statements {
                let read = statement.split(" IN (").next().unwrap();
                match reads.iter_mut().find(|(known, _)| known == read) {
                    Some((_, times)) => *times += 1,
                    None => reads.push((read.to_owned(), 1)),
                }
            }
            reads
        };
        for user_id in [None, Some(user_id.as_str())] {
            let one = recorded(&|| movies(user_id, 1).len(), 1);
            let all = recorded(&|| movies(user_id, COUNT).len(), COUNT as usize);
            let (one, all) = (reads(&one), reads(&all));
            assert_eq!(one.len(), all.len(), "one:\n{one:#?}\nall:\n{all:#?}");
            for ((read, once), (same, times)) in one.iter().zip(&all) {
                assert_eq!(read, same);
                assert!(*times <= once * 4, "{times} times: {read}");
            }

            let page = movies(user_id, COUNT);
            let film = page.iter().find(|item| item.name == "Film 00500").unwrap();
            assert_eq!(film.provider_ids, [("Tmdb".to_owned(), "00500".to_owned())]);
            assert_eq!(film.play_count, user_id.map(|_| 1));

            let ids: Vec<String> = page.into_iter().take(100).map(|item| item.id).collect();
            let details = |ids: &[String]| item_details(&cx, deadline, user_id, ids).unwrap();
            let one = recorded(&|| details(&ids[..1]).len(), 1);
            let all = recorded(&|| details(&ids).len(), 100);
            assert_eq!(all.len(), one.len(), "one:\n{one:#?}\nall:\n{all:#?}");
            assert_eq!(details(&ids)[50].people[0].name, "Al Pacino");

            let heat = &details(&[heat.to_string()])[0];
            assert_eq!(heat.versions.len(), 2, "{heat:?}");
            let kinds = heat.versions[0]
                .streams
                .iter()
                .map(|stream| stream.kind.as_str());
            assert_eq!(kinds.collect::<Vec<_>>(), ["Video", "Audio"]);
            assert_eq!(heat.versions[1].size, Some(1024));
            let printed = format!("{heat:?}");
            assert!(
                !printed.contains("Heat (1995)"),
                "a path or file name: {printed}"
            );
        }
    })
    .await
    .unwrap();
}

/// A film in two versions with two credits and a show, by id. The film's other
/// version and its second credit are rated above PG-13, and only the other
/// version has streams.
struct Rated {
    heat: String,
    other: String,
    show: String,
}

async fn rated_library(harness: &Harness, router: &axum::Router) -> (Rated, String, String) {
    std::fs::write(
        std::path::Path::new(&harness.movies_dir).join("Heat (1995)/movie.nfo"),
        "<movie><title>Heat</title>\
         <actor><name>Ada</name><type>Actor</type></actor>\
         <actor><name>Cy</name><type>Actor</type></actor></movie>",
    )
    .expect("nfo");
    let (admin, admin_id) = sign_in_and_scan(harness, router).await;
    let show = scan_a_show(harness, router, &admin, &admin_id).await;
    let uri = format!(
        "/Items?userId={admin_id}&recursive=true&includeItemTypes=Movie&fields=People,MediaSources"
    );
    let (status, films) = send(router, &admin, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "films: {films}");
    let film = &films["Items"][0];
    let heat = film["Id"].as_str().expect("the film").to_owned();
    let id_in = |list: &str, wanted: &dyn Fn(&serde_json::Value) -> bool| {
        let list = film[list].as_array().expect("a list");
        let found = list.iter().find(|one| wanted(one)).expect("one of them");
        found["Id"].as_str().expect("an id").to_owned()
    };
    let other = id_in("MediaSources", &|source| source["Id"] != heat.as_str());
    let second = id_in("People", &|person| person["Name"] == "Cy");
    save_video_and_audio(&harness.db, &[other.parse().unwrap()]).await;
    for id in [&other, &second] {
        let edit = ("OfficialRating", serde_json::json!("R"));
        edit_item(router, &admin, &admin_id, id, edit).await;
    }
    (Rated { heat, other, show }, admin, admin_id)
}

/// A plugin's query for everything the user may open, or the whole server.
fn plugin_query(user_id: Option<&str>) -> ferrofin_wasm::bindings::types::ItemQuery {
    use ferrofin_wasm::bindings::types::{ItemQuery, ItemScope};
    ItemQuery {
        scope: user_id.map_or(ItemScope::Server, |id| ItemScope::User(id.to_owned())),
        kinds: Vec::new(),
        parent_id: None,
        recursive: false,
        search_term: None,
        name: None,
        provider_ids: Vec::new(),
        studios: Vec::new(),
        tags: Vec::new(),
        person: None,
        limit: None,
        start_index: 0,
        count_total: false,
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        genres: Vec::new(),
        sort_by: None,
        sort_descending: false,
        ids: Vec::new(),
    }
}

/// An item's name, whether it is watched, its resume position and when it was
/// last played.
type WatchState = (String, bool, i64, Option<chrono::DateTime<chrono::Utc>>);

/// What a plugin reads about `ids` for a user: their watch states sorted by
/// name, and their details.
fn read_as_plugin(
    cx: &ferrofin_wasm::capabilities::Collaborators,
    user_id: &str,
    ids: &[String],
) -> (
    Vec<WatchState>,
    Vec<ferrofin_wasm::bindings::types::ItemDetail>,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let query = ferrofin_wasm::bindings::types::ItemQuery {
        ids: ids.to_vec(),
        ..plugin_query(Some(user_id))
    };
    let page = ferrofin_wasm::capabilities::query_items(cx, deadline, &query).unwrap();
    let mut states: Vec<WatchState> = page
        .items
        .into_iter()
        .map(|item| {
            (
                item.name,
                item.played.unwrap(),
                item.playback_position_ticks.unwrap(),
                item.last_played_date.map(|date| date.parse().unwrap()),
            )
        })
        .collect();
    states.sort();
    let details = ferrofin_wasm::capabilities::item_details(cx, deadline, Some(user_id), ids);
    (states, details.unwrap())
}

/// What a plugin reads about an item for someone is what `GET /Items` answers
/// them (gl-2373): a film watched on another of its versions and a show with
/// every episode watched are watched, the version they are part-way through
/// leads, and a version or a credited person above their parental limit is
/// left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_reads_what_the_api_answers_the_same_user() {
    let harness = boot(&[
        "Heat (1995)/Heat (1995) - 1080p.mkv",
        "Heat (1995)/Heat (1995) - 2160p.mkv",
    ])
    .await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let (Rated { heat, other, show }, admin, admin_id) = rated_library(&harness, &router).await;
    let limit = ("MaxParentalRating", serde_json::json!(13));
    let (limited, limited_id) = limited_user(&router, &admin, "rated", limit).await;
    let post = async |auth_header: &str, uri: String, body: Option<serde_json::Value>| {
        let (status, answer) = send(&router, auth_header, "POST", &uri, body).await;
        assert!(status.is_success(), "{uri}: {status} {answer}");
    };
    let uri = format!("/Shows/{show}/Episodes?userId={admin_id}");
    let (_, episodes) = send(&router, &admin, "GET", &uri, None).await;
    let episode = episodes["Items"][0]["Id"].as_str().expect("the episode");
    for (auth_header, user_id) in [(&admin, &admin_id), (&limited, &limited_id)] {
        let uri = format!("/UserPlayedItems/{episode}?userId={user_id}");
        post(auth_header, uri, None).await;
    }

    let cx = Arc::new(plugin_collaborators(&harness));
    // Finished on the other version, then part-way through it again.
    for position in [0_i64, 6_000_000_000] {
        let watched = serde_json::json!({
            "Played": true, "PlayCount": 1, "PlaybackPositionTicks": position,
            "LastPlayedDate": "2026-12-24T20:15:00Z",
        });
        let uri = format!("/UserItems/{other}/UserData?userId={admin_id}");
        post(&admin, uri, Some(watched)).await;
        for (auth_header, user_id, files, credits) in [
            (&admin, &admin_id, 2, &["Ada", "Cy"][..]),
            (&limited, &limited_id, 1, &["Ada"][..]),
        ] {
            let uri =
                format!("/Items?userId={user_id}&ids={heat},{show}&fields=People,MediaSources");
            let (status, page) = send(&router, auth_header, "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {page}");
            let page = page["Items"].as_array().expect("Items");
            let mut shown: Vec<WatchState> = page
                .iter()
                .map(|item| {
                    let state = &item["UserData"];
                    (
                        item["Name"].as_str().unwrap().to_owned(),
                        state["Played"].as_bool().unwrap(),
                        state["PlaybackPositionTicks"].as_i64().unwrap(),
                        state["LastPlayedDate"].as_str().map(|d| d.parse().unwrap()),
                    )
                })
                .collect();
            shown.sort();

            let (cx, user_id) = (Arc::clone(&cx), user_id.clone());
            let ids = [heat.clone(), show.clone()];
            let read = tokio::task::spawn_blocking(move || read_as_plugin(&cx, &user_id, &ids));
            let (told, details) = read.await.unwrap();
            assert_eq!(told, shown, "{files} files, at {position}");
            assert_eq!(told[0].1, files == 2, "the film, on its other version");
            assert!(told[1].1, "every episode of the show is watched");

            let film = page.iter().find(|item| item["Id"] == heat.as_str());
            let sources = film.unwrap()["MediaSources"].as_array().unwrap().iter();
            let shown: Vec<usize> = sources
                .map(|source| source["MediaStreams"].as_array().unwrap().len())
                .collect();
            let versions = details[0].versions.iter();
            let told: Vec<usize> = versions.map(|version| version.streams.len()).collect();
            assert_eq!(told, shown);
            assert_eq!(told.len(), files);
            if files == 2 {
                assert_eq!(told[0] == 2, position > 0, "the part-watched version leads");
            }
            let people = details[0].people.iter();
            let told: Vec<&str> = people.map(|person| person.name.as_str()).collect();
            assert_eq!(told, credits);
        }
    }
}
