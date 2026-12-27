//! The Schedules Direct listings provider through the Live TV manager, as
//! jellyfin-web's SD page drives it (`src/components/tvproviders/schedulesdirect.js`):
//! save the account with `ValidateLogin`, pick a lineup by postal code, save it
//! with `ValidateListings`, then let the guide refresh bind SD stations to the
//! tuner's channels.
//!
//! Each test gets its own cache directory: SD persists its daily limits there.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use ferrofin_db::Database;
use ferrofin_model::dto::NameValuePair;
use ferrofin_model::live_tv::{ListingsProviderInfo, TunerHostInfo};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::stubs::LiveTvManager;

use super::{FakeDto, as_xmltv, guide_of, hdhr_device, hdhr_tuner};
use crate::fetch::{RequestMethod, SourceFetcher, SourceRequest, SourceResponse};
use crate::manager::FerrofinLiveTvManager;
use crate::schedules_direct::API_URL;
use crate::schedules_direct::client_tests::dated_days;

/// One SD route: `(method, path, a string the JSON body must hold, status, body)`.
type Route = (RequestMethod, String, Option<String>, u16, String);

/// The tuner's playlist and the SD API: the playlist by URL, SD by
/// `(method, path)`, optionally narrowed by a string the request body holds
/// (a station id). Every SD request is recorded.
#[derive(Default)]
struct Upstream {
    sources: Mutex<HashMap<String, String>>,
    sd: Mutex<Vec<Route>>,
    sent: Mutex<Vec<SourceRequest>>,
    /// When set, each `/schedules` request waits for one permit.
    schedules_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

impl Upstream {
    fn serve(&self, url: &str, body: &str) {
        self.sources
            .lock()
            .unwrap()
            .insert(url.to_owned(), body.to_owned());
    }

    fn answer(&self, method: RequestMethod, path: &str, status: u16, body: &str) {
        self.answer_when(method, path, None, status, body);
    }

    /// [`answer`](Self::answer) for requests whose JSON body holds `needle`;
    /// such a route is tried before the plain one.
    fn answer_when(
        &self,
        method: RequestMethod,
        path: &str,
        needle: Option<&str>,
        status: u16,
        body: &str,
    ) {
        let mut routes = self.sd.lock().unwrap();
        routes.retain(|(m, p, n, _, _)| !(*m == method && p == path && n.as_deref() == needle));
        routes.push((
            method,
            path.to_owned(),
            needle.map(str::to_owned),
            status,
            body.to_owned(),
        ));
    }

    fn forget(&self, url: &str) {
        self.sources.lock().unwrap().remove(url);
    }

    fn sent(&self, path: &str) -> Vec<SourceRequest> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|r| sd_path(&r.url) == path)
            .cloned()
            .collect()
    }
}

fn sd_path(url: &str) -> &str {
    let rest = url.trim_prefix(API_URL);
    rest.split('?').next().unwrap_or(rest)
}

#[async_trait::async_trait]
impl SourceFetcher for Upstream {
    async fn fetch(&self, url: &str) -> Result<String, ServiceError> {
        self.sources
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| ServiceError::Backend(format!("no {url}")))
    }

    async fn send(&self, request: SourceRequest) -> Result<SourceResponse, ServiceError> {
        self.sent.lock().unwrap().push(request.clone());
        let path = sd_path(&request.url);
        let gate = self.schedules_gate.lock().unwrap().clone();
        if path == "/schedules"
            && let Some(gate) = gate
        {
            gate.acquire().await.expect("gate").forget();
        }
        let body = request
            .json
            .as_deref()
            .map_or_default(String::from_utf8_lossy);
        let routes = self.sd.lock().unwrap();
        let matches = |(m, p, _, _, _): &&Route| *m == request.method && p == path;
        let (status, reply) = routes
            .iter()
            .filter(matches)
            .find(|(_, _, needle, _, _)| needle.as_deref().is_some_and(|n| body.contains(n)))
            .or_else(|| {
                routes
                    .iter()
                    .filter(matches)
                    .find(|(_, _, needle, _, _)| needle.is_none())
            })
            .map_or((404, String::new()), |(_, _, _, status, body)| {
                (*status, body.clone())
            });
        let body = if path == "/schedules" {
            dated_days(request.json.as_deref(), reply)
        } else {
            reply
        };
        Ok(SourceResponse {
            status,
            body: body.into_bytes(),
        })
    }
}

async fn setup() -> (FerrofinLiveTvManager, Arc<Upstream>, tempfile::TempDir) {
    let upstream = Arc::new(Upstream::default());
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::connect_in_memory().await.expect("db");
    db.run_migrations().await.expect("migrate");
    let fetcher: Arc<dyn SourceFetcher> = upstream.clone();
    let mgr = FerrofinLiveTvManager::new(db, fetcher, "srv".to_owned(), dir.path())
        .with_dto(Arc::new(FakeDto));
    (mgr, upstream, dir)
}

/// What jellyfin-web's login step posts.
fn sd_account() -> ListingsProviderInfo {
    ListingsProviderInfo {
        type_: Some("SchedulesDirect".to_owned()),
        username: Some("user".to_owned()),
        password: Some("plain".into()),
        enable_all_tuners: true,
        path: None,
        ..ListingsProviderInfo::default()
    }
}

const TOKEN_OK: &str = r#"{"code":0,"message":"OK","token":"tok"}"#;

/// The lineup: station 20454 on channel 5, 10021 on channel 7.
const LINEUP: &str = r#"{"map":[{"stationID":"20454","logicalChannelNumber":"5"},
    {"stationID":"10021","logicalChannelNumber":"7"}],
  "stations":[{"stationID":"20454","name":"KFIVE","callsign":"KFVE"},
    {"stationID":"10021","name":"KSEVEN"}]}"#;

/// The tuner: one channel decorated with an SD station id, one SD cannot match.
const M3U: &str = "#EXTM3U\n\
    #EXTINF:-1 tvg-id=\"I20454.json.schedulesdirect.org\" tvg-chno=\"5\",Channel Five\nhttp://tuner/five\n\
    #EXTINF:-1 tvg-id=\"unmatched\" tvg-chno=\"9\",Nine\nhttp://tuner/nine\n";

/// The issue's red test: jellyfin-web's first save of an SD account has no
/// `Path`, and used to be refused with "listing provider Path is required".
/// It is stored once SD accepts the login.
#[tokio::test]
async fn a_schedules_direct_account_saves_without_a_path_after_logging_in() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);

    let saved = mgr
        .save_listing_provider(sd_account(), true, false)
        .await
        .expect("save");
    assert_eq!(saved.type_.as_deref(), Some("SchedulesDirect"));
    assert_eq!(saved.id.as_deref().map(str::len), Some(32));
    assert_eq!(upstream.sent("/token").len(), 1, "ValidateLogin logged in");

    let stored = mgr.get_listing_providers().await.expect("list");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].username.as_deref(), Some("user"));
}

/// A login SD refuses leaves nothing stored.
#[tokio::test]
async fn a_refused_login_stores_nothing() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.answer(
        RequestMethod::Post,
        "/token",
        400,
        r#"{"code":4003,"message":"Invalid user."}"#,
    );
    assert!(
        mgr.save_listing_provider(sd_account(), true, false)
            .await
            .is_err()
    );
    let listing_providers = mgr.get_listing_providers().await.expect("list");
    assert!(listing_providers.is_empty(), "{listing_providers:?}");
}

/// `ListingsManager.GetProvider`: a missing or unknown `Type` is no provider
/// (404), and XMLTV's `Validate` refuses a local file that does not exist
/// (404) while a URL is assumed valid.
#[tokio::test]
async fn the_provider_type_and_the_xmltv_file_are_validated() {
    let (mgr, _upstream, dir) = setup().await;
    for info in [
        ListingsProviderInfo {
            type_: None,
            path: Some("http://guide/xmltv.xml".to_owned()),
            ..ListingsProviderInfo::default()
        },
        ListingsProviderInfo {
            type_: Some("Emby".to_owned()),
            path: Some("http://guide/xmltv.xml".to_owned()),
            ..ListingsProviderInfo::default()
        },
        as_xmltv(ListingsProviderInfo {
            path: Some(dir.path().join("missing.xml").display().to_string()),
            ..ListingsProviderInfo::default()
        }),
        // A directory is not a file (`File.Exists`).
        as_xmltv(ListingsProviderInfo {
            path: Some(dir.path().display().to_string()),
            ..ListingsProviderInfo::default()
        }),
    ] {
        let err = mgr
            .save_listing_provider(info.clone(), false, false)
            .await
            .expect_err("refused");
        assert!(
            matches!(err, ServiceError::NotFound(_)),
            "{info:?}: {err:?}"
        );
    }

    let guide = dir.path().join("guide.xml");
    std::fs::write(&guide, "<tv/>").expect("write");
    for path in [
        guide.display().to_string(),
        "HTTP://guide/xmltv.xml".to_owned(),
    ] {
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some(path.clone()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("{path}: {e:?}"));
    }
    assert_eq!(mgr.get_listing_providers().await.expect("list").len(), 2);
}

/// The lineup picker: a saved SD provider's lineups are SD's headends for the
/// postal code and country the dashboard sends.
#[tokio::test]
async fn lineups_are_the_headends_for_the_postal_code() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(
        RequestMethod::Get,
        "/headends",
        200,
        r#"[{"headend":"90210","lineups":[{"name":"Antenna","lineup":"USA-OTA-90210"},
            {"name":"","uri":"/20141201/lineups/USA-CA00053-X"}]}]"#,
    );
    let id = mgr
        .save_listing_provider(sd_account(), false, false)
        .await
        .expect("save")
        .id
        .expect("id");

    let lineups = mgr
        .get_lineups(Some(&id), None, Some("USA"), Some("90210"))
        .await
        .expect("lineups");
    let pairs: Vec<_> = lineups
        .iter()
        .map(|l| (l.name.as_deref(), l.id.as_deref()))
        .collect();
    assert_eq!(
        pairs,
        [
            (Some("Antenna"), Some("USA-OTA-90210")),
            (None, Some("USA-CA00053-X")),
        ]
    );
    assert_eq!(
        upstream.sent("/headends")[0].url,
        format!("{API_URL}/headends?country=USA&postalcode=90210")
    );
}

/// The listings step: `ValidateListings` adds a lineup the account does not
/// have yet.
#[tokio::test]
async fn saving_the_lineup_adds_it_to_the_account() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups", 200, r#"{"lineups":[]}"#);
    upstream.answer(RequestMethod::Put, "/lineups/USA-OTA-90210", 200, "{}");
    mgr.save_listing_provider(
        ListingsProviderInfo {
            listings_id: Some("USA-OTA-90210".to_owned()),
            zip_code: Some("90210".to_owned()),
            country: Some("USA".to_owned()),
            ..sd_account()
        },
        false,
        true,
    )
    .await
    .expect("save");
    assert_eq!(upstream.sent("/lineups/USA-OTA-90210").len(), 1);
}

/// A tuner over [`M3U`] and an SD provider on `USA-OTA-90210`.
async fn tuner_and_sd_provider(mgr: &FerrofinLiveTvManager, upstream: &Upstream) -> String {
    upstream.serve("http://tuner/playlist.m3u", M3U);
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, LINEUP);
    mgr.save_tuner_host(TunerHostInfo {
        type_: Some("m3u".to_owned()),
        url: Some("http://tuner/playlist.m3u".to_owned()),
        ..TunerHostInfo::default()
    })
    .await
    .expect("tuner");
    mgr.save_listing_provider(
        ListingsProviderInfo {
            listings_id: Some("USA-OTA-90210".to_owned()),
            ..sd_account()
        },
        false,
        false,
    )
    .await
    .expect("provider")
    .id
    .expect("id")
}

/// The channel-mapping dialog names SD and lists the lineup's stations.
#[tokio::test]
async fn channel_mapping_lists_the_lineups_stations() {
    let (mgr, upstream, _dir) = setup().await;
    let id = tuner_and_sd_provider(&mgr, &upstream).await;
    mgr.refresh_guide().await.expect("refresh");

    let options = mgr.get_channel_mapping_options(&id).await.expect("options");
    assert_eq!(options.provider_name.as_deref(), Some("Schedules Direct"));
    let stations: Vec<_> = options
        .provider_channels
        .iter()
        .map(|c| (c.id.as_deref(), c.name.as_deref()))
        .collect();
    assert_eq!(
        stations,
        [
            (Some("20454"), Some("KFIVE")),
            (Some("10021"), Some("KSEVEN"))
        ]
    );
    // The decorated tvg-id binds Channel Five to station 20454.
    let five = options
        .tuner_channels
        .iter()
        .find(|c| c.name.as_deref() == Some("5 Channel Five"))
        .expect("channel five");
    assert_eq!(five.provider_channel_id.as_deref(), Some("20454"));
}

/// While SD must not be asked the dialog says why, not that the lineup is
/// empty, and a mapping that cannot be answered is not stored: trying again
/// would remove it.
#[tokio::test]
async fn channel_mapping_says_why_there_are_no_stations() {
    let (mgr, upstream, _dir) = setup().await;
    let id = tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.answer(RequestMethod::Get, "/status", 403, r#"{"code":4010}"#);
    let err = mgr
        .get_channel_mapping_options(&id)
        .await
        .expect_err("refused");
    assert!(
        matches!(&err, ServiceError::Unauthorized(m) if m.contains("save the listings provider")),
        "{err:?}"
    );
    mgr.set_channel_mapping(&id, "tuner", "20454")
        .await
        .expect_err("refused");
    let stored = mgr.listing_provider_by_id(&id).await.expect("provider");
    assert_eq!(stored.channel_mappings.len(), 0);
}

/// A restart on a day whose limit was reached reads the marker file, and the
/// refresh does not log in to learn it again.
#[tokio::test]
async fn a_refresh_on_a_limited_day_does_not_log_in() {
    let (mgr, upstream, dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f0Z").to_string();
    std::fs::write(dir.path().join("sd-metadata-limit.txt"), now).expect("marker");
    mgr.refresh_guide().await.expect("refresh");
    assert_eq!(upstream.sent("/token").len(), 0);
}

fn airing_at(offset_minutes: i64) -> String {
    use chrono::Timelike as _;
    (Utc::now() + Duration::minutes(offset_minutes))
        .with_nanosecond(0)
        .expect("valid")
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// The guide refresh asks SD only for the station a tuner channel binds to,
/// and stores its airings the way `GuideManager.GetProgram` does.
#[tokio::test]
async fn the_guide_refresh_stores_the_bound_stations_airings() {
    let (mgr, upstream, _dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.answer(
        RequestMethod::Post,
        "/schedules",
        200,
        &format!(
            r#"[{{"stationID":"20454","programs":[
                {{"programID":"EP000014577244","airDateTime":"{}","duration":1800,"new":true,
                  "md5":"e1TFMdJbWpCuNdChl3/Xbw","audioProperties":["DD 5.1"],"videoProperties":["hdtv"]}},
                {{"programID":"MV000000010000","airDateTime":"{}","duration":7200}}]}}]"#,
            airing_at(60),
            airing_at(90)
        ),
    );
    upstream.answer(
        RequestMethod::Post,
        "/programs",
        200,
        r#"[{"programID":"EP000014577244","titles":[{"title120":"Show"}],"entityType":"Episode",
             "episodeTitle150":"Pilot","genres":["News"],"metadata":[{"Gracenote":{"season":1,"episode":2}}]},
            {"programID":"MV000000010000","titles":[{"title120":"Film"}],"entityType":"Movie",
             "movie":{"year":"1999"},"originalAirDate":"1999-06-01"}]"#,
    );

    mgr.refresh_guide().await.expect("refresh");

    // Only station 20454 was asked about: 10021 has no tuner channel.
    let schedules = upstream.sent("/schedules");
    assert_eq!(schedules.len(), 1);
    let body: serde_json::Value =
        serde_json::from_slice(schedules[0].json.as_deref().expect("body")).expect("json");
    assert_eq!(body[0]["stationID"], "20454");

    let programs = mgr
        .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
        .await
        .expect("programs");
    assert_eq!(programs.total_record_count, 2);
    let by_name = |name: &str| {
        programs
            .items
            .iter()
            .find(|p| p.name.as_deref() == Some(name))
            .cloned()
            .expect(name)
    };
    let episode = by_name("Show");
    assert_eq!(episode.is_series, Some(true));
    assert_eq!(episode.is_news, Some(true));
    assert_eq!(episode.episode_title.as_deref(), Some("Pilot"));
    assert_eq!(
        (episode.parent_index_number, episode.index_number),
        (Some(1), Some(2))
    );
    assert_eq!(episode.is_repeat, None, "marked new");
    assert_eq!(episode.run_time_ticks, Some(18_000_000_000));
    let movie = by_name("Film");
    assert_eq!(movie.is_movie, Some(true));
    assert_eq!(movie.is_repeat, Some(true));
    assert_eq!(movie.production_year, Some(1999));
    // Both on the one bound channel.
    assert!(episode.channel_id.is_some());
    assert_eq!(episode.channel_id, movie.channel_id);

    // gl-763: what `GetProgram` takes from the listing beyond the airing's
    // columns is stored with it, for the item mirror.
    let ids: Vec<uuid::Uuid> = crate::guide_repository::all_program_ids(&mgr.db)
        .await
        .expect("ids")
        .iter()
        .map(|id| uuid::Uuid::parse_str(id).expect("guid"))
        .collect();
    let rows = crate::guide_repository::program_rows_by_ids(&mgr.db, &ids)
        .await
        .expect("rows");
    let listing = |title: &str| {
        let row = rows.values().find(|r| r.title == title).expect(title);
        (
            row.etag.clone(),
            row.audio,
            row.is_hd,
            row.original_air_date.as_deref().map(|d| d[..10].to_owned()),
            row.series_zap2it.clone(),
        )
    };
    assert_eq!(
        listing("Show"),
        (
            Some("e1TFMdJbWpCuNdChl3/Xbw".to_owned()),
            Some(3), // DolbyDigital
            Some(true),
            None,
            Some("EP00001457".to_owned()),
        )
    );
    assert_eq!(
        listing("Film"),
        (
            None,
            Some(1),
            Some(false),
            Some("1999-06-01".to_owned()),
            None
        )
    );
}

/// How many airings the guide holds.
async fn count(mgr: &FerrofinLiveTvManager) -> usize {
    mgr.get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
        .await
        .expect("programs")
        .items
        .len()
}

/// While SD is unavailable (here its metadata daily limit), a refresh keeps
/// the stored guide instead of draining it, and asks SD nothing more.
#[tokio::test]
async fn an_unavailable_schedules_direct_keeps_the_stored_guide() {
    let (mgr, upstream, _dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.answer(
        RequestMethod::Post,
        "/schedules",
        200,
        &format!(
            r#"[{{"stationID":"20454","programs":[{{"programID":"EP000014577244","airDateTime":"{}","duration":1800}}]}}]"#,
            airing_at(60)
        ),
    );
    upstream.answer(
        RequestMethod::Post,
        "/programs",
        200,
        r#"[{"programID":"EP000014577244","titles":[{"title120":"Show"}]}]"#,
    );
    mgr.refresh_guide().await.expect("first refresh");
    assert_eq!(count(&mgr).await, 1);

    upstream.answer(RequestMethod::Post, "/schedules", 403, r#"{"code":4009}"#);
    mgr.refresh_guide().await.expect("limited refresh");
    assert_eq!(count(&mgr).await, 1, "the stored guide is kept");
    mgr.refresh_guide().await.expect("refresh within the limit");
    assert_eq!(count(&mgr).await, 1);
    assert_eq!(
        upstream.sent("/schedules").len(),
        2,
        "no request while limited"
    );
}

/// One airing an hour out, as a `/schedules` response.
fn one_airing() -> String {
    format!(
        r#"[{{"stationID":"20454","programs":[{{"programID":"EP000014577244","airDateTime":"{}","duration":1800}}]}}]"#,
        airing_at(60)
    )
}

/// The `/programs` details of that airing, titled `title`.
fn titled(title: &str) -> String {
    format!(r#"[{{"programID":"EP000014577244","titles":[{{"title120":"{title}"}}]}}]"#)
}

/// The airings' `(channel id, name)`, sorted.
async fn airings(mgr: &FerrofinLiveTvManager) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = mgr
        .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
        .await
        .expect("programs")
        .items
        .into_iter()
        .map(|p| {
            (
                p.channel_id.map_or_default(|id| id.to_string()),
                p.name.unwrap_or_default(),
            )
        })
        .collect();
    out.sort();
    out
}

/// A station that two tuner channels bind to is asked for once, and its
/// airings go onto both channels (`ListingsManager` builds one programme per
/// tuner channel, suffixing the id with the channel's).
#[tokio::test]
async fn one_station_feeds_every_channel_bound_to_it() {
    let (mgr, upstream, _dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.serve(
        "http://tuner/playlist.m3u",
        "#EXTM3U\n\
         #EXTINF:-1 tvg-id=\"I20454.json.schedulesdirect.org\",Five East\nhttp://tuner/five-east\n\
         #EXTINF:-1 tvg-id=\"I20454.json.schedulesdirect.org\",Five West\nhttp://tuner/five-west\n",
    );
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    mgr.refresh_guide().await.expect("refresh");

    assert_eq!(upstream.sent("/schedules").len(), 1);
    let rows = airings(&mgr).await;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].0, rows[1].0, "one airing per channel");
    assert!(rows.iter().all(|(_, name)| name == "Show"));
}

/// A provider enabled for one tuner binds only that tuner's channels
/// (`IsListingProviderEnabledForTuner`), so SD is asked only for their
/// stations.
#[tokio::test]
async fn a_provider_enabled_for_one_tuner_binds_only_its_channels() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, LINEUP);
    upstream.serve(
        "http://tuner/a.m3u",
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"I20454.json.schedulesdirect.org\",Five\nhttp://tuner/five\n",
    );
    upstream.serve(
        "http://tuner/b.m3u",
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"I10021.json.schedulesdirect.org\",Seven\nhttp://tuner/seven\n",
    );
    let mut ids = Vec::new();
    for url in ["http://tuner/a.m3u", "http://tuner/b.m3u"] {
        ids.push(
            mgr.save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some(url.to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("tuner")
            .id
            .expect("id"),
        );
    }
    mgr.save_listing_provider(
        ListingsProviderInfo {
            listings_id: Some("USA-OTA-90210".to_owned()),
            enable_all_tuners: false,
            enabled_tuners: vec![Some(ids[0].clone())],
            ..sd_account()
        },
        false,
        false,
    )
    .await
    .expect("provider");
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    mgr.refresh_guide().await.expect("refresh");

    let schedules = upstream.sent("/schedules");
    assert_eq!(schedules.len(), 1);
    let body: serde_json::Value =
        serde_json::from_slice(schedules[0].json.as_deref().expect("body")).expect("json");
    assert_eq!(body[0]["stationID"], "20454");
    assert_eq!(airings(&mgr).await.len(), 1);
}

/// An HDHomeRun channel binds to an SD station through a mapping keyed on its
/// `hdhr_{GuideNumber}` id (`GetEpgChannelFromTunerChannel`'s
/// `GetMappedChannel(tunerChannel.Id, …)`): nothing else matches here, so SD is
/// asked for that station only because the mapping applied.
#[tokio::test]
async fn an_hdhomerun_channel_binds_to_the_station_mapped_to_its_hdhr_id() {
    let (mgr, upstream, _dir) = setup().await;
    for (url, body) in hdhr_device() {
        upstream.serve(&url, &body);
    }
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, LINEUP);
    mgr.save_tuner_host(hdhr_tuner()).await.expect("tuner");
    mgr.save_listing_provider(
        ListingsProviderInfo {
            listings_id: Some("USA-OTA-90210".to_owned()),
            channel_mappings: vec![Some(NameValuePair {
                name: Some("hdhr_4.1".to_owned()),
                value: Some("20454".to_owned()),
            })],
            ..sd_account()
        },
        false,
        false,
    )
    .await
    .expect("provider");
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    mgr.refresh_guide().await.expect("refresh");

    let schedules = upstream.sent("/schedules");
    assert_eq!(schedules.len(), 1);
    let body: serde_json::Value =
        serde_json::from_slice(schedules[0].json.as_deref().expect("body")).expect("json");
    assert_eq!(body[0]["stationID"], "20454");
    let channel = crate::manager::internal_channel_id("hdhr_4.1").to_string();
    assert_eq!(airings(&mgr).await, [(channel, "Show".to_owned())]);
}

/// A tuner whose playlist cannot be read binds no station this pass, so SD
/// is not asked, and the refresh keeps the guide its channels had.
#[tokio::test]
async fn a_tuner_that_cannot_be_read_keeps_its_channels_guide() {
    let (mgr, upstream, _dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    mgr.refresh_guide().await.expect("first refresh");
    assert_eq!(airings(&mgr).await.len(), 1);

    upstream.forget("http://tuner/playlist.m3u");
    mgr.refresh_guide()
        .await
        .expect("refresh without the tuner");
    assert_eq!(airings(&mgr).await.len(), 1, "the stored guide is kept");
    assert_eq!(upstream.sent("/schedules").len(), 1);
}

/// A station SD fails to answer keeps its stored airings while the stations
/// read this pass are replaced (`RefreshChannelsInternal` goes on per
/// channel; `hasErrors` keeps the clean-up from draining the rest).
#[tokio::test]
async fn a_failing_station_keeps_its_guide_while_the_others_refresh() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.serve(
        "http://tuner/playlist.m3u",
        "#EXTM3U\n\
         #EXTINF:-1 tvg-id=\"I20454.json.schedulesdirect.org\",Five\nhttp://tuner/five\n\
         #EXTINF:-1 tvg-id=\"I10021.json.schedulesdirect.org\",Seven\nhttp://tuner/seven\n",
    );
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, LINEUP);
    mgr.save_tuner_host(TunerHostInfo {
        type_: Some("m3u".to_owned()),
        url: Some("http://tuner/playlist.m3u".to_owned()),
        ..TunerHostInfo::default()
    })
    .await
    .expect("tuner");
    mgr.save_listing_provider(
        ListingsProviderInfo {
            listings_id: Some("USA-OTA-90210".to_owned()),
            ..sd_account()
        },
        false,
        false,
    )
    .await
    .expect("provider");
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Old"));
    mgr.refresh_guide().await.expect("first refresh");
    assert_eq!(airings(&mgr).await.len(), 2);

    upstream.answer_when(RequestMethod::Post, "/schedules", Some("10021"), 500, "");
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("New"));
    mgr.refresh_guide().await.expect("partial refresh");
    let names: Vec<String> = airings(&mgr).await.into_iter().map(|(_, n)| n).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(sorted, ["New", "Old"], "{names:?}");
}

/// A stored airing, "Show", with a one-off recording scheduled on it.
async fn a_stored_airing_with_a_timer() -> (
    FerrofinLiveTvManager,
    Arc<Upstream>,
    tempfile::TempDir,
    String,
) {
    let (mgr, upstream, dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    mgr.refresh_guide().await.expect("first refresh");
    let program = mgr
        .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
        .await
        .expect("programs")
        .items
        .pop()
        .expect("the airing");
    let defaults = mgr
        .get_new_timer_defaults(Some(program.id))
        .await
        .expect("defaults");
    let timer = mgr
        .create_timer(super::timer_from_defaults(&defaults))
        .await
        .expect("timer");
    (mgr, upstream, dir, timer)
}

/// gl-2134: Schedules Direct sends some refusals as HTTP 200 with a `code` in
/// the body, for the whole reply or for one entry of it. Read as "no data",
/// each of these emptied the station's guide, and the one-off recording
/// scheduled on the airing went with it. Neither may happen with the copy the
/// last refresh cached, which can stand in, or without it.
#[rstest::rstest]
#[case::lineup_offline(
    RequestMethod::Get,
    "/lineups/USA-OTA-90210",
    r#"{"response":"SERVICE_OFFLINE","code":3000,"message":"Server offline for maintenance."}"#
)]
#[case::lineup_unknown_code(RequestMethod::Get, "/lineups/USA-OTA-90210", r#"{"code":9999}"#)]
#[case::lineup_message_not_a_string(
    RequestMethod::Get,
    "/lineups/USA-OTA-90210",
    r#"{"code":3000,"message":{"en":"Offline"}}"#
)]
#[case::lineup_null(RequestMethod::Get, "/lineups/USA-OTA-90210", "null")]
#[case::schedules_null(RequestMethod::Post, "/schedules", "null")]
#[case::station_queued(
    RequestMethod::Post,
    "/schedules",
    r#"{"stationID":"20454","response":"SCHEDULE_QUEUED","code":7100}"#
)]
#[case::one_day_queued(
    RequestMethod::Post,
    "/schedules",
    r#"[{"stationID":"20454","programs":[{"programID":"EP000014577244","airDateTime":"{later}","duration":1800}]},
        {"stationID":"20454","response":"SCHEDULE_QUEUED","code":7100,"message":"Queued."}]"#
)]
#[case::programs_null(RequestMethod::Post, "/programs", "null")]
#[case::program_queued(
    RequestMethod::Post,
    "/programs",
    r#"[{"programID":"EP000014577244","response":"PROGRAMID_QUEUED","code":6001}]"#
)]
#[case::md5s_offline(RequestMethod::Post, "/schedules/md5", r#"{"code":3000}"#)]
#[case::md5s_limit(RequestMethod::Post, "/schedules/md5", r#"{"code":4009}"#)]
#[case::md5s_of_a_day_offline(
    RequestMethod::Post,
    "/schedules/md5",
    r#"{"20454":{"2015-03-13":{"code":3000}}}"#
)]
#[tokio::test]
async fn a_refusal_in_a_200_keeps_the_stored_airings_and_their_timers(
    #[case] method: RequestMethod,
    #[case] path: &str,
    #[case] refusal: &str,
    #[values(true, false)] cached: bool,
) {
    let (mgr, upstream, dir, timer) = a_stored_airing_with_a_timer().await;
    let cache = dir.path().join("schedulesdirect");
    assert!(cache.exists());
    if !cached {
        std::fs::rename(&cache, dir.path().join("gone")).expect("move away");
    }
    if path == "/schedules/md5" {
        // What it stops: a station without programmes, which clears the guide.
        let none = r#"[{"stationID":"20454","programs":[]}]"#;
        upstream.answer(RequestMethod::Post, "/schedules", 200, none);
    }
    let stored = airings(&mgr).await;
    assert_eq!(stored.len(), 1);

    // The day that did come is read next to the cached copy of the refused one.
    let added = usize::from(cached && refusal.contains("{later}"));
    // 24 hours after the stored airing (`one_airing`, in 60 minutes): always another UTC day.
    let refusal = refusal.replace("{later}", &airing_at(25 * 60));
    upstream.answer(method, path, 200, &refusal);
    mgr.refresh_guide().await.expect("refused refresh");

    let kept = airings(&mgr).await;
    assert!(kept.starts_with(&stored), "the stored guide is kept");
    assert_eq!(kept.len(), stored.len() + added);
    assert!(
        mgr.get_timer(&timer).await.expect("timer").is_some(),
        "the scheduled recording is kept"
    );
}

/// While SD says it is offline nothing it would answer is read: here a station
/// without programmes, which would clear the guide.
#[tokio::test]
async fn an_offline_service_keeps_the_stored_airings() {
    let (mgr, upstream, _dir, _timer) = a_stored_airing_with_a_timer().await;
    let stored = airings(&mgr).await;
    upstream.answer(
        RequestMethod::Get,
        "/status",
        200,
        r#"{"systemStatus":[{"status":"Offline"}]}"#,
    );
    upstream.answer(
        RequestMethod::Post,
        "/schedules",
        200,
        r#"[{"stationID":"20454","programs":[]}]"#,
    );
    // A save forgets the last status check, which else counts for ten minutes.
    let save = mgr
        .schedules_direct
        .validate(&sd_account(), false, false)
        .await;
    save.expect("saved");
    mgr.refresh_guide().await.expect("offline refresh");
    assert_eq!(airings(&mgr).await, stored);
}

/// The other side of the rule above: a station that answers without a code
/// and has no programmes is read as it is, and its stored airings go.
#[tokio::test]
async fn a_station_without_programmes_clears_its_guide() {
    let (mgr, upstream, _dir, _timer) = a_stored_airing_with_a_timer().await;
    upstream.answer(
        RequestMethod::Post,
        "/schedules",
        200,
        r#"[{"stationID":"20454","programs":[]}]"#,
    );
    mgr.refresh_guide().await.expect("refresh");
    assert_eq!(count(&mgr).await, 0);
    assert_eq!(
        upstream.sent("/programs").len(),
        1,
        "no programme to ask about the second time"
    );
}

/// So does a station whose days Schedules Direct says it will never have, which
/// is no longer asked for.
#[tokio::test]
async fn days_that_will_never_exist_clear_the_guide() {
    let (mgr, upstream, _dir, _timer) = a_stored_airing_with_a_timer().await;
    let body = upstream.sent("/schedules/md5")[0].json.clone();
    let body: serde_json::Value = serde_json::from_slice(&body.expect("body")).expect("json");
    let days = body[0]["date"].as_array().expect("dates").iter();
    let never = days.map(|day| {
        let day = day.as_str().expect("date").to_owned();
        (day, serde_json::json!({"code": 7020}))
    });
    let never = serde_json::json!({"20454": never.collect::<serde_json::Map<_, _>>()});
    let never = never.to_string();
    upstream.answer(RequestMethod::Post, "/schedules/md5", 200, &never);
    mgr.refresh_guide().await.expect("refresh");
    assert_eq!(count(&mgr).await, 0);
    assert_eq!(upstream.sent("/schedules").len(), 1);
}

/// `ListingsManagerTests.GetProgramsAsync_FirstProviderCannotListChannels_FallsBackToTheNext`
/// (jellyfin/jellyfin#18048).
#[tokio::test]
async fn a_provider_that_cannot_list_channels_falls_back_to_the_next() {
    let (mgr, upstream, _dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 500, "");
    upstream.serve(
        "http://tuner/playlist.m3u",
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"one.tv\",Channel One\nhttp://tuner/one\n",
    );
    let guide = guide_of(&[("one.tv", 60, 120, "Second", "News")]);
    upstream.serve("http://guide/xmltv.xml", &guide);
    let xmltv = as_xmltv(ListingsProviderInfo {
        path: Some("http://guide/xmltv.xml".to_owned()),
        enable_all_tuners: true,
        ..ListingsProviderInfo::default()
    });
    mgr.save_listing_provider(xmltv, false, false)
        .await
        .expect("provider");
    mgr.refresh_guide().await.expect("refresh");
    let names: Vec<_> = airings(&mgr).await.into_iter().map(|(_, n)| n).collect();
    assert_eq!(names, ["Second"]);
}

/// Channel One (`one.tv`) and Channel Two (`two.tv`) on one tuner, `guide` from
/// an XMLTV provider, and an SD provider that has the airing "Sd" on every
/// station and `mappings` from tuner channel to station. SD is added last.
/// Answers the XMLTV provider's id.
async fn xmltv_then_sd(
    mgr: &FerrofinLiveTvManager,
    upstream: &Upstream,
    guide: &str,
    mappings: &[(&str, &str)],
) -> String {
    save_tuner(mgr, upstream, "http://tuner/playlist.m3u", super::M3U).await;
    let id = save_xmltv(mgr, upstream, guide).await;
    save_sd(mgr, upstream, "USA-OTA-90210", mappings).await;
    id
}

async fn save_tuner(mgr: &FerrofinLiveTvManager, upstream: &Upstream, url: &str, playlist: &str) {
    upstream.serve(url, playlist);
    mgr.save_tuner_host(TunerHostInfo {
        type_: Some("m3u".to_owned()),
        url: Some(url.to_owned()),
        ..TunerHostInfo::default()
    })
    .await
    .expect("tuner");
}

async fn save_xmltv(mgr: &FerrofinLiveTvManager, upstream: &Upstream, guide: &str) -> String {
    upstream.serve("http://guide/xmltv.xml", guide);
    let info = as_xmltv(ListingsProviderInfo {
        path: Some("http://guide/xmltv.xml".to_owned()),
        enable_all_tuners: true,
        ..ListingsProviderInfo::default()
    });
    let saved = mgr.save_listing_provider(info, false, false).await;
    saved.expect("xmltv provider").id.expect("id")
}

async fn save_sd(
    mgr: &FerrofinLiveTvManager,
    upstream: &Upstream,
    lineup: &str,
    mappings: &[(&str, &str)],
) {
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, LINEUP);
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Sd"));
    let mappings = mappings.iter();
    let info = ListingsProviderInfo {
        listings_id: Some(lineup.to_owned()),
        channel_mappings: mappings
            .map(|(name, value)| Some(NameValuePair::new(*name, *value)))
            .collect(),
        ..sd_account()
    };
    let saved = mgr.save_listing_provider(info, false, false).await;
    saved.expect("sd provider");
}

/// Refreshes the guide and answers the stations SD was asked for, in order,
/// the same ones by every request that names one.
async fn stations_asked(mgr: &FerrofinLiveTvManager, upstream: &Upstream) -> Vec<String> {
    upstream.sent.lock().unwrap().clear();
    mgr.refresh_guide().await.expect("refresh");
    let asked = |path| -> Vec<String> {
        let sent = upstream.sent(path);
        let station = |r: &SourceRequest| {
            let body: serde_json::Value =
                serde_json::from_slice(r.json.as_deref().expect("body")).expect("json");
            body[0]["stationID"].as_str().expect("station").to_owned()
        };
        sent.iter().map(station).collect()
    };
    let stations = asked("/schedules");
    assert_eq!(asked("/schedules/md5"), stations);
    stations
}

/// Each channel's name and its airings' titles.
async fn titles(mgr: &FerrofinLiveTvManager) -> Vec<(String, String)> {
    let guide = super::guide_by_channel(mgr).await.into_iter();
    guide.map(|(name, (_, t))| (name, t.join(","))).collect()
}

/// [`titles`] as a test writes them.
fn on(channels: &[(&str, &str)]) -> Vec<(String, String)> {
    let channels = channels.iter();
    channels
        .map(|(name, titles)| ((*name).to_owned(), (*titles).to_owned()))
        .collect()
}

const ONE_AND_TWO: &[(&str, &str)] = &[("one.tv", "20454"), ("two.tv", "10021")];

/// gl-1999: `ListingsManager.GetProgramsAsync` stops at the first provider with
/// airings for the channel, so SD is not asked for a station whose channel an
/// XMLTV provider added earlier fills. Added first, SD is asked for both. Either
/// way a second refresh keeps the guide and the recordings scheduled on it.
#[rstest::rstest]
#[case::xmltv_first(true, &["10021"], "Xmltv")]
#[case::schedules_direct_first(false, &["10021", "20454"], "Sd")]
#[tokio::test]
async fn a_station_whose_channel_an_earlier_provider_fills_is_not_asked_for(
    #[case] xmltv_first: bool,
    #[case] stations: &[&str],
    #[case] on_one: &str,
) {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    if xmltv_first {
        xmltv_then_sd(&mgr, &upstream, &guide, ONE_AND_TWO).await;
    } else {
        save_tuner(&mgr, &upstream, "http://tuner/playlist.m3u", super::M3U).await;
        save_sd(&mgr, &upstream, "USA-OTA-90210", ONE_AND_TWO).await;
        save_xmltv(&mgr, &upstream, &guide).await;
    }
    let expected = on(&[("Channel One", on_one), ("Channel Two", "Sd")]);
    assert_eq!(stations_asked(&mgr, &upstream).await, stations);
    assert_eq!(titles(&mgr).await, expected);

    let timers = record_all(&mgr).await;
    assert_eq!(stations_asked(&mgr, &upstream).await, stations);
    assert_eq!(titles(&mgr).await, expected);
    assert_eq!(timers_left(&mgr, &timers).await, 2);
}

/// Schedules a recording of every airing, two of them, and answers the timers.
async fn record_all(mgr: &FerrofinLiveTvManager) -> Vec<String> {
    let mut timers = Vec::new();
    let query = InternalItemsQuery::default();
    let programs = mgr.get_programs(&query, &DtoOptions::default()).await;
    for program in programs.expect("programs").items {
        let defaults = mgr.get_new_timer_defaults(Some(program.id)).await;
        let timer = super::timer_from_defaults(&defaults.expect("defaults"));
        timers.push(mgr.create_timer(timer).await.expect("timer"));
    }
    assert_eq!(timers.len(), 2);
    timers
}

/// How many of `timers` are still there.
async fn timers_left(mgr: &FerrofinLiveTvManager, timers: &[String]) -> usize {
    let mut left = 0;
    for timer in timers {
        left += usize::from(mgr.get_timer(timer).await.expect("timer").is_some());
    }
    left
}

/// A station two channels take their listings from is left alone only when an
/// earlier provider fills both.
#[rstest::rstest]
#[case::both_filled(&["one.tv", "two.tv"], &[], "Xmltv")]
#[case::one_filled(&["one.tv"], &["20454"], "Sd")]
#[tokio::test]
async fn a_station_is_asked_for_while_one_of_its_channels_is_not_filled(
    #[case] on_air: &[&str],
    #[case] stations: &[&str],
    #[case] on_two: &str,
) {
    let (mgr, upstream, _dir) = setup().await;
    let airings = on_air.iter().map(|id| (*id, 60, 120, "Xmltv", "News"));
    let guide = guide_of(&airings.collect::<Vec<_>>());
    let both = [("one.tv", "20454"), ("two.tv", "20454")];
    xmltv_then_sd(&mgr, &upstream, &guide, &both).await;
    assert_eq!(stations_asked(&mgr, &upstream).await, stations);
    let expected = on(&[("Channel One", "Xmltv"), ("Channel Two", on_two)]);
    assert_eq!(titles(&mgr).await, expected);
}

/// Of two SD providers the second is asked only for the channel the first has no
/// airings for, or could not read.
#[rstest::rstest]
#[case::no_airings(200, r#"[{"stationID":"10021","programs":[]}]"#)]
#[case::unreadable(500, "")]
#[tokio::test]
async fn a_second_schedules_direct_is_asked_for_what_the_first_leaves(
    #[case] status: u16,
    #[case] reply: &str,
) {
    let (mgr, upstream, _dir) = setup().await;
    save_tuner(&mgr, &upstream, "http://tuner/playlist.m3u", super::M3U).await;
    save_sd(&mgr, &upstream, "USA-OTA-90210", ONE_AND_TWO).await;
    let second = [("one.tv", "30001"), ("two.tv", "30002")];
    save_sd(&mgr, &upstream, "USA-SECOND", &second).await;
    let lineup = LINEUP.replace("20454", "30001").replace("10021", "30002");
    upstream.answer(RequestMethod::Get, "/lineups/USA-SECOND", 200, &lineup);
    let two = Some("10021");
    upstream.answer_when(RequestMethod::Post, "/schedules", two, status, reply);

    let stations = stations_asked(&mgr, &upstream).await;
    assert_eq!(stations, ["10021", "20454", "30002"]);
    let expected = on(&[("Channel One", "Sd"), ("Channel Two", "Sd")]);
    assert_eq!(titles(&mgr).await, expected);
}

/// An earlier provider that binds the channel but will put nothing on it, or
/// cannot be read, leaves the channel to SD.
#[rstest::rstest]
#[case::no_airing(guide_of(&[]))]
#[case::airing_over(guide_of(&[("one.tv", -300, -180, "Xmltv", "News")]))]
#[case::airing_past_the_window(guide_of(&[("one.tv", 43_200, 43_260, "Xmltv", "News")]))]
#[case::another_channels_airing(guide_of(&[("ONE.TV", 60, 120, "Xmltv", "News")]))]
#[case::cut_short(guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]).replace("</tv>", "<"))]
#[case::empty_download(String::new())]
#[tokio::test]
async fn schedules_direct_is_asked_when_the_earlier_provider_will_not_fill(#[case] guide: String) {
    let (mgr, upstream, _dir) = setup().await;
    xmltv_then_sd(&mgr, &upstream, &guide, ONE_AND_TWO).await;
    let stations = stations_asked(&mgr, &upstream).await;
    assert_eq!(stations, ["10021", "20454"]);
    let expected = on(&[("Channel One", "Sd"), ("Channel Two", "Sd")]);
    assert_eq!(titles(&mgr).await, expected);
}

/// An earlier provider that is not enabled for the channel's tuner fills nothing
/// on it, whatever its guide holds.
#[tokio::test]
async fn an_earlier_provider_of_another_tuner_does_not_count() {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    let id = xmltv_then_sd(&mgr, &upstream, &guide, ONE_AND_TWO).await;
    let mut info = mgr.listing_provider_by_id(&id).await.expect("provider");
    info.enable_all_tuners = false;
    info.enabled_tuners = vec![Some("another".to_owned())];
    let saved = mgr.save_listing_provider(info, false, false).await;
    saved.expect("xmltv provider");

    let stations = stations_asked(&mgr, &upstream).await;
    assert_eq!(stations, ["10021", "20454"]);
    let expected = on(&[("Channel One", "Sd"), ("Channel Two", "Sd")]);
    assert_eq!(titles(&mgr).await, expected);
}

/// The lineup still lends its logos (`AddProviderMetadata`) when the only
/// stations SD was asked for cannot be read.
#[tokio::test]
async fn a_failed_station_does_not_cost_the_filled_channels_their_logos() {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    xmltv_then_sd(&mgr, &upstream, &guide, ONE_AND_TWO).await;
    let lineup = LINEUP
        .replace(
            "\"KFIVE\"",
            "\"KFIVE\",\"logo\":{\"URL\":\"https://sd/5.png\"}",
        )
        .replace(
            "\"KSEVEN\"",
            "\"KSEVEN\",\"logo\":{\"URL\":\"https://sd/7.png\"}",
        );
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, &lineup);
    upstream.answer_when(RequestMethod::Post, "/schedules", Some("10021"), 500, "");
    assert_eq!(stations_asked(&mgr, &upstream).await, ["10021"]);
    let guide = super::guide_by_channel(&mgr).await;
    let logo = |channel: &str| guide[channel].0.clone();
    assert_eq!(logo("Channel One").as_deref(), Some("https://sd/5.png"));
    assert_eq!(logo("Channel Two").as_deref(), Some("https://sd/7.png"));
}

/// A playlist that lists one stream twice makes one stored channel, its last
/// entry. The XMLTV guide matches only the first entry, so it will not fill the
/// channel, and SD must be asked.
#[tokio::test]
async fn a_channel_listed_twice_is_judged_by_the_entry_that_is_stored() {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    xmltv_then_sd(&mgr, &upstream, &guide, &[("last.tv", "20454")]).await;
    upstream.serve(
        "http://tuner/playlist.m3u",
        "#EXTM3U\n\
         #EXTINF:-1 tvg-id=\"one.tv\",First entry\nhttp://tuner/one\n\
         #EXTINF:-1 tvg-id=\"last.tv\",Last entry\nhttp://tuner/one\n",
    );
    assert_eq!(stations_asked(&mgr, &upstream).await, ["20454"]);
    assert_eq!(titles(&mgr).await, on(&[("Last entry", "Sd")]));
}

/// The channels of a tuner that cannot be read stay stored, and the refresh does
/// not see what they need: a station one of them shares with a filled channel is
/// asked for, as it was before.
#[tokio::test]
async fn a_station_a_missing_tuner_shares_is_still_asked_for() {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    let two = "#EXTM3U\n#EXTINF:-1 tvg-id=\"two.tv\",Channel Two\nhttp://tuner/b\n";
    save_tuner(&mgr, &upstream, "http://tuner/b.m3u", two).await;
    let both = [("one.tv", "20454"), ("two.tv", "20454")];
    xmltv_then_sd(&mgr, &upstream, &guide, &both).await;
    let one = "#EXTM3U\n#EXTINF:-1 tvg-id=\"one.tv\",Channel One\nhttp://tuner/a\n";
    upstream.serve("http://tuner/playlist.m3u", one);
    mgr.refresh_guide().await.expect("first refresh");

    upstream.forget("http://tuner/b.m3u");
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("New"));
    assert_eq!(stations_asked(&mgr, &upstream).await, ["20454"]);
    let expected = on(&[("Channel One", "Xmltv"), ("Channel Two", "New")]);
    assert_eq!(titles(&mgr).await, expected);
}

/// Refreshes the guide, with `change` made while SD is being asked, after the
/// XMLTV guide was looked through and before anything is written.
async fn refresh_during(
    mgr: &FerrofinLiveTvManager,
    upstream: &Upstream,
    change: impl AsyncFnOnce(),
) -> Result<(), ServiceError> {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *upstream.schedules_gate.lock().unwrap() = Some(Arc::clone(&gate));
    upstream.sent.lock().unwrap().clear();
    let refresh = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.refresh_guide().await }
    });
    until_schedules_sent(upstream, 1).await;
    change().await;
    gate.add_permits(100);
    refresh.await.expect("join")
}

/// The XMLTV guide's file is damaged after the refresh saw an airing for the
/// channel in it, and before it wrote them. SD was not asked, so the refresh
/// fails and the channel keeps its stored airings and the recording on them;
/// the next one finds the guide unreadable and asks SD.
#[tokio::test]
async fn a_guide_damaged_during_the_refresh_costs_the_channel_nothing() {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    let id = xmltv_then_sd(&mgr, &upstream, &guide, ONE_AND_TWO).await;
    mgr.refresh_guide().await.expect("first refresh");
    let stored = on(&[("Channel One", "Xmltv"), ("Channel Two", "Sd")]);
    assert_eq!(titles(&mgr).await, stored);
    let timers = record_all(&mgr).await;

    let file = mgr.xmltv.cache_file_for_test(&id);
    let error = refresh_during(&mgr, &upstream, async || {
        let file = std::fs::File::options().write(true).open(&file);
        let half = guide.len() as u64 / 2;
        file.expect("cached guide").set_len(half).expect("cut");
    })
    .await
    .expect_err("the second read fails");
    assert!(error.to_string().contains("second read"), "{error}");
    assert_eq!(titles(&mgr).await, stored);
    assert_eq!(timers_left(&mgr, &timers).await, 2);

    let stations = stations_asked(&mgr, &upstream).await;
    assert_eq!(stations, ["10021", "20454"]);
    let expected = on(&[("Channel One", "Sd"), ("Channel Two", "Sd")]);
    assert_eq!(titles(&mgr).await, expected);
}

/// A mapping saved, and with it the cached guide dropped, while SD is being
/// asked: this refresh ends as it began, and the one the save queues asks SD for
/// the channel the mapping took from the XMLTV guide.
#[tokio::test]
async fn a_mapping_changed_during_the_refresh_counts_from_the_next() {
    let (mgr, upstream, _dir) = setup().await;
    let guide = guide_of(&[("one.tv", 60, 120, "Xmltv", "News")]);
    let id = xmltv_then_sd(&mgr, &upstream, &guide, ONE_AND_TWO).await;
    // By its `tvg-id` alone, so that the mapping decides.
    let playlist = super::M3U.replace("Channel One", "Uno");
    upstream.serve("http://tuner/playlist.m3u", &playlist);

    refresh_during(&mgr, &upstream, async || {
        let mut info = mgr.listing_provider_by_id(&id).await.expect("provider");
        info.channel_mappings = vec![Some(NameValuePair::new("one.tv", "nowhere"))];
        let saved = mgr.save_listing_provider(info, false, false).await;
        saved.expect("mapping");
    })
    .await
    .expect("refresh");
    let expected = on(&[("Channel Two", "Sd"), ("Uno", "Xmltv")]);
    assert_eq!(titles(&mgr).await, expected);

    let stations = stations_asked(&mgr, &upstream).await;
    assert_eq!(stations, ["10021", "20454"]);
    let expected = on(&[("Channel Two", "Sd"), ("Uno", "Sd")]);
    assert_eq!(titles(&mgr).await, expected);
}

/// What `/status` says of the account and its lineup reaches the log, and stops
/// nothing (`IsSystemOnline`, `GetLineup`).
#[tokio::test]
async fn a_deleted_lineup_and_an_ending_subscription_are_warned_about() {
    let (mgr, upstream, _dir) = setup().await;
    tuner_and_sd_provider(&mgr, &upstream).await;
    let expires = airing_at(24 * 60);
    let status = format!(
        r#"{{"account":{{"expires":"{expires}"}},"lineups":[{{"ID":"usa-ota-90210","isDeleted":true}}]}}"#
    );
    upstream.answer(RequestMethod::Get, "/status", 200, &status);
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    let logs = super::CapturedLogs::default();
    let guard = logs.install();
    mgr.refresh_guide().await.expect("refresh");
    drop(guard);
    for warning in ["no longer has this lineup", "subscription ends soon"] {
        assert_eq!(logs.lines_at("WARN", warning).len(), 1, "{}", logs.text());
    }
    assert_eq!(count(&mgr).await, 1);
}

/// Waits (bounded) until `upstream` has seen `count` `/schedules` requests.
async fn until_schedules_sent(upstream: &Upstream, count: usize) {
    for _ in 0..500 {
        if upstream.sent("/schedules").len() >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{count} /schedules requests never came");
}

/// `CancelIfRunningAndQueue`: a refresh started while another is still asking
/// SD for stations supersedes it. The older pass stops before its next station
/// and writes nothing; the newer one asks for every station and writes the
/// guide. Two stations, two passes: three `/schedules` requests, not four.
#[tokio::test]
async fn a_newer_refresh_supersedes_one_still_asking_schedules_direct() {
    let (mgr, upstream, _dir) = setup().await;
    upstream.serve(
        "http://tuner/playlist.m3u",
        "#EXTM3U\n\
         #EXTINF:-1 tvg-id=\"I20454.json.schedulesdirect.org\",Five\nhttp://tuner/five\n\
         #EXTINF:-1 tvg-id=\"I10021.json.schedulesdirect.org\",Seven\nhttp://tuner/seven\n",
    );
    upstream.answer(RequestMethod::Post, "/token", 200, TOKEN_OK);
    upstream.answer(RequestMethod::Get, "/lineups/USA-OTA-90210", 200, LINEUP);
    upstream.answer(RequestMethod::Post, "/schedules", 200, &one_airing());
    upstream.answer(RequestMethod::Post, "/programs", 200, &titled("Show"));
    mgr.save_tuner_host(TunerHostInfo {
        type_: Some("m3u".to_owned()),
        url: Some("http://tuner/playlist.m3u".to_owned()),
        ..TunerHostInfo::default()
    })
    .await
    .expect("tuner");
    mgr.save_listing_provider(
        ListingsProviderInfo {
            listings_id: Some("USA-OTA-90210".to_owned()),
            ..sd_account()
        },
        false,
        false,
    )
    .await
    .expect("provider");

    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *upstream.schedules_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let mgr = Arc::new(mgr);
    let first = tokio::spawn({
        let mgr = Arc::clone(&mgr);
        async move { mgr.refresh_guide().await }
    });
    until_schedules_sent(&upstream, 1).await;
    let second = tokio::spawn({
        let mgr = Arc::clone(&mgr);
        async move { mgr.refresh_guide().await }
    });
    until_schedules_sent(&upstream, 2).await;
    gate.add_permits(100);
    first.await.expect("join").expect("first refresh");
    second.await.expect("join").expect("second refresh");

    assert_eq!(upstream.sent("/schedules").len(), 3);
    assert_eq!(airings(&mgr).await.len(), 2);
}
