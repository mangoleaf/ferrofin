//! What a guide refresh asks Schedules Direct for, against a fake that builds
//! its replies from the days and programmes asked about.
//!
//! The fake and the cases named after an upstream test are
//! `SchedulesDirectTests` of jellyfin/jellyfin#18048 (`85fa90cb75`,
//! `tests/Jellyfin.LiveTv.Tests/Listings/SchedulesDirectTests.cs`),
//! transliterated.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use ferrofin_model::live_tv::ListingsProviderInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::stubs::SchedulesDirectImages as _;
use rstest::rstest;
use serde_json::{Value, json};

use super::client_tests::info;
use super::guide::SdProgram;
use super::{API_URL, SchedulesDirect};
use crate::fetch::{SourceFetcher, SourceRequest, SourceResponse};

const STATION: &str = "20454";
const FIRST: &str = "EP000000010001";
const SECOND: &str = "EP000000020001";
const LINEUP: &str = "USA-OTA-90210";

/// What the fake answers. The names are upstream's `FakeServer`'s where it has
/// them.
#[derive(Default)]
struct Answers {
    /// What each day's md5 starts with.
    md5_salt: &'static str,
    /// A date whose md5 differs.
    changed_date: Option<String>,
    /// The title of every programme.
    title: &'static str,
    /// A code for every day of `/schedules/md5`.
    md5_error: i64,
    /// What `/schedules/md5` answers the next requests instead, in turn.
    md5_replies: Vec<(u16, String)>,
    /// Makes `/schedules` a queued station's bare object with this time.
    retry_time: Option<DateTime<Utc>>,
    /// A code for the whole of `/schedules`.
    station_error: i64,
    /// The dates `/schedules` answers with this entry instead, or leaves out.
    refused_dates: Vec<(String, Option<Value>)>,
    empty_lineup: bool,
    has_artwork: bool,
    second_program: bool,
    /// A code for the programmes of `/programs`, or for this one only.
    program_error: i64,
    queued_program: Option<&'static str>,
    /// The `modified` date of [`LINEUP`] in `/status`.
    lineup_modified: Option<&'static str>,
}

#[derive(Default)]
struct FakeServer {
    answers: Mutex<Answers>,
    requests: Mutex<Vec<(String, Value)>>,
}

impl FakeServer {
    fn set(&self, change: impl FnOnce(&mut Answers)) {
        change(&mut self.answers.lock().unwrap());
    }

    /// The JSON bodies sent to `path`.
    fn sent(&self, path: &str) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        let bodies = requests.iter().filter(|(sent, _)| sent == path);
        bodies.map(|(_, body)| body.clone()).collect()
    }

    fn count(&self, path: &str) -> usize {
        self.sent(path).len()
    }

    /// The paths asked for since the last call, in order.
    fn take(&self) -> Vec<String> {
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        requests.into_iter().map(|(path, _)| path).collect()
    }
}

impl Answers {
    fn md5(&self, date: &str) -> String {
        let changed = self.changed_date.as_deref() == Some(date);
        format!("{}{date}", if changed { "changed" } else { self.md5_salt })
    }

    fn respond(&mut self, path: &str, body: &Value) -> (u16, String) {
        let dates: Vec<&str> = body[0]["date"]
            .as_array()
            .map_or_default(|dates| dates.iter().filter_map(Value::as_str).collect());
        let reply = match path {
            "/token" => json!({"code": 0, "message": "OK", "token": "the-token"}),
            "/status" => json!({
                "code": 0,
                "account": {"maxLineups": 4},
                "lineups": [{"lineup": LINEUP, "modified": self.lineup_modified}],
                "systemStatus": [{"status": "Online", "message": "test"}],
            }),
            "/schedules/md5" => {
                if !self.md5_replies.is_empty() {
                    return self.md5_replies.remove(0);
                }
                let days = dates.iter().map(|date| {
                    let entry = if self.md5_error == 0 {
                        json!({"code": 0, "message": "OK", "md5": self.md5(date)})
                    } else {
                        json!({"code": self.md5_error, "message": "test"})
                    };
                    ((*date).to_owned(), entry)
                });
                json!({STATION: Value::Object(days.collect())})
            }
            "/schedules" if self.station_error != 0 => json!({"code": self.station_error}),
            "/schedules" => match self.retry_time {
                Some(at) => json!({
                    "response": "SCHEDULE_QUEUED", "code": 7100, "stationID": STATION,
                    "retryTime": at.to_rfc3339_opts(SecondsFormat::Secs, true),
                }),
                None => dates.iter().filter_map(|date| self.day(date)).collect(),
            },
            "/programs" => {
                let ids = body.as_array().expect("ids").iter();
                ids.map(|id| self.program(id.as_str().expect("id")))
                    .collect()
            }
            "/metadata/programs/" => json!([{"programID": FIRST, "data": [{
                "width": "120", "height": "180", "uri": "assets/p1_b.jpg", "text": "yes",
            }]}]),
            "/lineups/USA-OTA-90210" if self.empty_lineup => json!({}),
            "/lineups/USA-OTA-90210" => json!({
                "map": [{"stationID": STATION, "channel": "5"}],
                "stations": [{"stationID": STATION, "name": "Test", "callsign": "TST"}],
            }),
            _ => return (404, "{}".to_owned()),
        };
        (200, reply.to_string())
    }

    /// One day of `/schedules`; `None` for one it leaves out.
    fn day(&self, date: &str) -> Option<Value> {
        let mut refused = self.refused_dates.iter();
        if let Some((_, entry)) = refused.find(|(refused, _)| refused == date) {
            return entry.clone();
        }
        let airing = |id: &str, hour: u32| {
            json!({"programID": id, "airDateTime": format!("{date}T{hour}:00:00Z"),
                   "duration": 1800, "md5": "x"})
        };
        let mut programs = vec![airing(FIRST, 12)];
        if self.second_program {
            programs.push(airing(SECOND, 14));
        }
        Some(json!({"stationID": STATION, "programs": programs,
                    "metadata": {"md5": self.md5(date), "startDate": date}}))
    }

    fn program(&self, id: &str) -> Value {
        if self.program_error != 0 && self.queued_program.is_none_or(|queued| queued == id) {
            return json!({"programID": id, "code": self.program_error, "message": "test"});
        }
        json!({"programID": id, "titles": [{"title120": self.title}],
               "genres": ["News"], "originalAirDate": "2015-03-01",
               "cast": [{"name": "Someone"}], "hasImageArtwork": self.has_artwork})
    }
}

#[async_trait::async_trait]
impl SourceFetcher for FakeServer {
    async fn fetch(&self, url: &str) -> Result<String, ServiceError> {
        Err(ServiceError::backend(format!("unexpected fetch of {url}")))
    }

    async fn send(&self, request: SourceRequest) -> Result<SourceResponse, ServiceError> {
        let path = request.url.trim_prefix(API_URL).to_owned();
        let json = request.json.as_deref();
        let body = json.map_or(Value::Null, |b| serde_json::from_slice(b).expect("json"));
        let (status, reply) = self.answers.lock().unwrap().respond(&path, &body);
        self.requests.lock().unwrap().push((path, body));
        Ok(SourceResponse {
            status,
            body: reply.into_bytes(),
        })
    }
}

/// A provider over a fake and a cache directory. [`Self::restart`] gives the
/// next process's.
struct Setup {
    server: Arc<FakeServer>,
    dir: tempfile::TempDir,
    sd: SchedulesDirect,
}

impl Setup {
    fn new(change: impl FnOnce(&mut Answers)) -> Self {
        let server = Arc::new(FakeServer::default());
        server.set(change);
        let dir = tempfile::tempdir().expect("tempdir");
        let sd = SchedulesDirect::new(server.clone(), dir.path());
        Self { server, dir, sd }
    }

    fn restart(&mut self) {
        self.sd = SchedulesDirect::new(self.server.clone(), self.dir.path());
    }

    /// The station's airings from now to this time tomorrow.
    async fn refresh(&self) -> Result<Option<Vec<SdProgram>>, ServiceError> {
        let now = Utc::now();
        self.sd
            .get_programs(&info(), STATION, now, now + Duration::days(1))
            .await
    }

    async fn programs(&self) -> Vec<SdProgram> {
        self.refresh().await.expect("read").expect("available")
    }

    /// The dates the first request to `/schedules/md5` asked about.
    fn dates(&self) -> Vec<String> {
        let sent = self.server.sent("/schedules/md5");
        serde_json::from_value(sent[0][0]["date"].clone()).expect("dates")
    }

    fn cache_path(&self, name: &str) -> PathBuf {
        self.dir.path().join("schedulesdirect").join(name)
    }

    /// The cached file of the station, as JSON.
    fn cached(&self) -> Value {
        let file = std::fs::File::open(self.cache_path("schedules/20454.json.gz")).expect("file");
        serde_json::from_reader(flate2::read::GzDecoder::new(file)).expect("json")
    }
}

/// `GetProgramsAsync_UnchangedMd5_ServesSecondRefreshFromCache`: only the md5
/// request goes out, after a restart as before one, and the airings are the
/// same to the last field.
#[tokio::test]
async fn an_unchanged_station_is_served_from_the_cache() {
    let mut setup = Setup::new(|a| a.second_program = true);
    let first = setup.programs().await;
    assert_ne!(first, []);
    assert_eq!(
        setup.server.take(),
        [
            "/token",
            "/status",
            "/schedules/md5",
            "/schedules",
            "/programs"
        ]
    );

    assert_eq!(setup.programs().await, first);
    assert_eq!(setup.server.take(), ["/schedules/md5"]);

    setup.restart();
    assert_eq!(setup.programs().await, first);
    assert_eq!(setup.server.take(), ["/token", "/status", "/schedules/md5"]);
}

/// `GetProgramsAsync_ChangedMd5_DownloadsTheScheduleAgain`: the changed day is
/// downloaded, and nothing else.
#[tokio::test]
async fn a_changed_day_is_downloaded_again() {
    let setup = Setup::new(|a| a.title = "Old");
    setup.programs().await;
    let changed = setup.dates()[1].clone();
    setup.server.set(|a| {
        a.changed_date = Some(changed.clone());
        a.title = "New";
        a.second_program = true;
    });
    let programs = setup.programs().await;
    let day = |p: &&SdProgram| p.start.format("%Y-%m-%d").to_string() == changed;
    assert_eq!(programs.iter().filter(day).count(), 2);
    assert_eq!(programs.len(), setup.dates().len() + 1);
    assert!(programs.iter().all(|p| p.name == "New"), "{programs:?}");
    assert_eq!(
        setup.server.sent("/schedules")[1][0]["date"],
        json!([changed])
    );
    setup.programs().await;
    assert_eq!(setup.server.count("/schedules"), 2);
}

/// Whatever `/schedules/md5` answers but an md5 the day is stored under, the
/// day is downloaded: here every one of them changed.
#[rstest]
#[case::failed(500, "boom")]
#[case::not_json(200, "<html>")]
#[case::null(200, "null")]
#[case::array(200, "[]")]
#[case::another_station(200, r#"{"1":{}}"#)]
#[case::station_without_days(200, r#"{"20454":{}}"#)]
#[case::station_is_an_array(200, r#"{"20454":[]}"#)]
#[case::station_refused(200, r#"{"20454":{"code":7030,"message":"SCHEDULE_NOT_IN_LINEUP"}}"#)]
#[case::whole_reply_refused(200, r#"{"code":7100}"#)]
#[case::days_queued(200, r#"{"20454":{"DATE":{"code":7100}}}"#)]
#[case::days_without_md5(200, r#"{"20454":{"DATE":{"code":0}}}"#)]
#[case::days_with_blank_md5(200, r#"{"20454":{"DATE":{"code":0,"md5":""}}}"#)]
#[tokio::test]
async fn without_an_md5_every_day_is_downloaded(#[case] status: u16, #[case] reply: &str) {
    let setup = Setup::new(|a| a.title = "Old");
    setup.programs().await;
    let days = setup.dates().len();
    let reply = reply.replace("DATE", &setup.dates()[0]);
    setup.server.set(|a| {
        a.title = "New";
        a.md5_replies = vec![(status, reply)];
    });
    let programs = setup.programs().await;
    assert_eq!(programs.len(), days);
    assert!(programs.iter().all(|p| p.name == "New"), "{programs:?}");
    let sent = setup.server.sent("/schedules");
    assert_eq!(sent[1][0]["date"].as_array().map(Vec::len), Some(days));
}

/// A cache file that is not what was written is downloaded again, md5s
/// unchanged, and replaced.
#[rstest]
#[case::empty(|_: Vec<u8>| Vec::new())]
#[case::cut_short(|mut file: Vec<u8>| { file.truncate(file.len() / 2); file })]
#[case::one_byte_changed(|mut file: Vec<u8>| { let at = file.len() / 2; file[at] ^= 1; file })]
#[case::not_gzip(|_: Vec<u8>| b"{}".to_vec())]
#[case::without_its_programmes(|file: Vec<u8>| {
    let mut json: Value =
        serde_json::from_reader(flate2::read::GzDecoder::new(&file[..])).expect("json");
    json["programs"] = json!({});
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(json.to_string().as_bytes()).expect("gzip");
    gzip.finish().expect("gzip")
})]
#[tokio::test]
async fn a_damaged_cache_file_is_downloaded_again(#[case] damage: fn(Vec<u8>) -> Vec<u8>) {
    let setup = Setup::new(|_| {});
    let first = setup.programs().await;
    let path = setup.cache_path("schedules/20454.json.gz");
    let good = std::fs::read(&path).expect("file");
    std::fs::write(&path, damage(good.clone())).expect("damage");
    assert_eq!(setup.programs().await, first);
    assert_eq!(setup.server.count("/schedules"), 2);
    assert_eq!(setup.programs().await, first);
    assert_eq!(setup.server.count("/schedules"), 2);
}

/// A cache that cannot be written costs the requests, not the guide.
#[tokio::test]
async fn an_unwritable_cache_does_not_stop_the_guide() {
    let setup = Setup::new(|a| a.lineup_modified = Some("2026-09-14T00:00:00Z"));
    std::fs::write(setup.dir.path().join("schedulesdirect"), "a file").expect("block");
    for _ in 0..2 {
        assert_ne!(setup.programs().await, []);
        assert!(channels(&setup).await.is_some());
    }
    assert_eq!(setup.server.count("/schedules"), 2);
}

/// `GetProgramsAsync_Md5SaysDateIsOutOfRange_DoesNotRequestTheSchedule`: a day
/// Schedules Direct will never have has no airings and is not asked for, a copy
/// of it from before notwithstanding.
#[rstest]
#[case(7020)]
#[case(7030)]
#[case(2200)]
#[case(2201)]
#[tokio::test]
async fn a_day_that_will_never_exist_is_not_requested(#[case] code: i64) {
    let setup = Setup::new(|a| a.md5_error = code);
    assert_eq!(setup.programs().await, []);
    assert_eq!(setup.server.count("/schedules/md5"), 1);
    assert_eq!(setup.server.count("/schedules"), 0);

    setup.server.set(|a| a.md5_error = 0);
    assert_ne!(setup.programs().await, []);
    setup.server.set(|a| a.md5_error = code);
    assert_eq!(setup.programs().await, []);
    assert_eq!(setup.server.count("/schedules"), 1);
}

/// `GetProgramsAsync_ScheduleQueued_HonoursRetryTime` and
/// `GetProgramsAsync_ScheduleQueuedRetryTimePassed_AsksAgain`: a queued station
/// fails at once, and is not asked for again before the time it gave.
#[rstest]
#[case::pending(600, 1)]
#[case::passed(-1, 2)]
#[tokio::test]
async fn a_queued_station_is_left_alone_until_its_retry_time(
    #[case] seconds: i64,
    #[case] requests: usize,
) {
    let retry_time = Utc::now() + Duration::seconds(seconds);
    let setup = Setup::new(|a| a.retry_time = Some(retry_time));
    let err = setup.refresh().await.expect_err("queued");
    assert!(err.to_string().contains("code 7100"), "{err}");
    let err = setup.refresh().await.expect_err("still queued");
    let skipped = err.to_string().contains("it is queued");
    assert_eq!(skipped, requests == 1, "{err}");
    assert_eq!(setup.server.count("/schedules"), requests);
}

/// `GetProgramsAsync_OneDayQueuedNextToCachedDays_ServesThePreviousCopy`: the
/// day would otherwise be missing, and the guide refresh would delete it. It is
/// not taken for the new one: the next refresh asks again.
#[tokio::test]
async fn a_queued_day_is_filled_from_the_previous_copy() {
    let setup = Setup::new(|a| a.title = "Old");
    let first = setup.programs().await;
    let changed = setup.dates()[0].clone();
    setup.server.set(|a| {
        a.changed_date = Some(changed);
        a.retry_time = Some(Utc::now() + Duration::minutes(10));
        a.title = "New";
    });
    assert_eq!(setup.programs().await, first);
    assert_eq!(setup.server.count("/schedules"), 2);
    // Within the retry time it is not asked for at all.
    assert_eq!(setup.programs().await, first);
    assert_eq!(setup.server.count("/schedules"), 2);

    setup.server.set(|a| a.retry_time = None);
    setup.sd.state.queued_days.lock().unwrap().clear();
    assert!(setup.programs().await.iter().all(|p| p.name == "New"));
    assert_eq!(setup.server.count("/schedules"), 3);
}

/// One day the reply refuses, or leaves out with no word, is unknown: without
/// a previous copy the station fails. The days that came are kept, so the next
/// refresh asks for that one only, and the retry time is not theirs.
#[rstest]
#[case::queued(Some(json!({"stationID": STATION, "code": 7100, "retryTime": "2999-01-01T00:00:00Z"})), "code 7100")]
#[case::queued_no_time(Some(json!({"stationID": STATION, "code": 7100, "retryTime": "soon"})), "code 7100")]
#[case::unknown_code(Some(json!({"stationID": STATION, "code": 9999})), "code 9999")]
#[case::left_out(None, "not in the reply")]
#[case::without_its_date(Some(json!({"stationID": STATION, "programs": []})), "not in the reply")]
#[tokio::test]
async fn a_missing_day_fails_the_station(#[case] entry: Option<Value>, #[case] why: &str) {
    let setup = Setup::new(|a| a.md5_replies = vec![(500, String::new())]);
    setup.refresh().await.expect("dates").expect("available");
    let dates = setup.dates();
    let _ = std::fs::remove_file(setup.cache_path("schedules/20454.json.gz"));
    setup.server.take();

    let refused = dates[0].clone();
    setup
        .server
        .set(|a| a.refused_dates = vec![(refused.clone(), entry)]);
    let err = setup.refresh().await.expect_err("a day is missing");
    assert!(err.to_string().contains(why), "{err}");
    assert!(err.to_string().contains(&refused), "{err}");

    setup.server.set(|a| a.refused_dates = Vec::new());
    setup.sd.state.queued_days.lock().unwrap().retain(|day, _| {
        assert_eq!(*day, format!("{STATION}|{refused}"));
        false
    });
    assert_eq!(setup.programs().await.len(), dates.len());
    assert_eq!(
        setup.server.sent("/schedules")[1][0]["date"],
        json!([refused])
    );
}

/// The day `/schedules` says will never exist, where the md5 request failed:
/// the others are read.
#[tokio::test]
async fn a_day_refused_for_good_does_not_fail_the_station() {
    let setup = Setup::new(|_| {});
    let first = setup.programs().await;
    let refused = setup.dates()[0].clone();
    setup.server.set(|a| {
        a.md5_replies = vec![(500, String::new())];
        a.refused_dates = vec![(refused, Some(json!({"stationID": STATION, "code": 7020})))];
    });
    assert_eq!(setup.programs().await, first[1..]);
}

/// A day the reply leaves out is unknown even next to one refused for good: the
/// refusal is about one day, and names none.
#[tokio::test]
async fn a_day_left_out_next_to_a_refused_one_fails_the_station() {
    let mut setup = Setup::new(|_| {});
    let first = setup.programs().await;
    let dates = setup.dates();
    let left_out = (dates[1].clone(), None);
    let refused = Some(json!({"stationID": STATION, "code": 7020}));
    setup.server.set(|a| {
        a.md5_salt = "changed";
        a.refused_dates = vec![(dates[0].clone(), refused), left_out];
    });
    // The copies from before stand in.
    assert_eq!(setup.programs().await, first);
    std::fs::remove_file(setup.cache_path("schedules/20454.json.gz")).expect("remove");
    setup.restart();
    setup.refresh().await.expect_err("a day is missing");
}

/// The whole station refused says nothing about its days, whatever the code:
/// Schedules Direct has just given their md5s.
#[rstest]
#[case(7030)]
#[case(2201)]
#[case(9999)]
#[tokio::test]
async fn a_refused_station_is_not_an_empty_one(#[case] code: i64) {
    let setup = Setup::new(|a| a.station_error = code);
    let err = setup.refresh().await.expect_err("refused");
    assert!(err.to_string().contains(&format!("code {code}")), "{err}");
}

/// `GetProgramsAsync_ProgramQueued_DoesNotCacheTheIncompleteDay`.
#[tokio::test]
async fn a_day_with_a_queued_programme_is_not_cached() {
    let setup = Setup::new(|a| a.program_error = 6001);
    let err = setup.refresh().await.expect_err("queued");
    assert!(err.to_string().contains(FIRST), "{err}");
    setup.server.set(|a| a.program_error = 0);
    assert_ne!(setup.programs().await, []);
    assert_eq!(setup.server.count("/programs"), 2);
}

/// `GetProgramsAsync_ProgramQueuedAfterGoodRefresh_KeepsItsAirings`: the
/// details from before stand in, until the programme is ready: that need not
/// change the day's md5.
#[rstest]
#[case::every_programme(None)]
#[case::one_programme(Some(SECOND))]
#[tokio::test]
async fn a_queued_programme_keeps_its_airings(#[case] queued: Option<&'static str>) {
    let setup = Setup::new(|a| {
        a.second_program = true;
        a.title = "Old";
    });
    let first = setup.programs().await;
    setup.server.set(|a| {
        a.md5_salt = "changed";
        a.title = "New";
        a.program_error = 6001;
        a.queued_program = queued;
    });
    let second = setup.programs().await;
    let ids = |programs: &[SdProgram]| programs.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&second), ids(&first));
    let old = second.iter().filter(|p| p.name == "Old").count();
    assert_eq!(
        old,
        if queued.is_some() {
            first.len() / 2
        } else {
            first.len()
        }
    );

    setup.server.set(|a| a.program_error = 0);
    assert!(setup.programs().await.iter().all(|p| p.name == "New"));
}

/// `GetProgramsAsync_StopCodeOnMd5_DoesNotRequestSchedules`, for the whole reply
/// and for one day of it.
#[rstest]
#[case(200, r#"{"code":3000}"#)]
#[case(403, r#"{"code":4009}"#)]
#[case(200, r#"{"20454":{"2015-03-13":{"code":3000}}}"#)]
#[tokio::test]
async fn a_stop_code_on_the_md5s_stops_the_station(#[case] status: u16, #[case] reply: &str) {
    let setup = Setup::new(|a| a.md5_replies = vec![(status, reply.to_owned())]);
    assert_eq!(setup.refresh().await.expect("unavailable"), None);
    assert_eq!(setup.server.count("/schedules"), 0);
}

/// Nor does one inside the schedules reply let the programmes be asked for.
#[tokio::test]
async fn a_stop_code_on_a_day_stops_the_programmes() {
    let setup = Setup::new(|a| a.md5_replies = vec![(500, String::new())]);
    setup.programs().await;
    let refused = setup.dates()[0].clone();
    setup.server.set(|a| {
        a.md5_salt = "changed";
        a.refused_dates = vec![(refused, Some(json!({"code": 3000})))];
    });
    setup.refresh().await.expect_err("offline");
    assert_eq!(setup.server.count("/schedules"), 2);
    assert_eq!(setup.server.count("/programs"), 1);
}

/// `GetProgramsAsync_TokenRejected_LogsInAgain`.
#[rstest]
#[case(1004)]
#[case(1010)]
#[tokio::test]
async fn a_token_rejected_on_the_md5s_is_replaced(#[case] code: i64) {
    let reply = json!({"code": code}).to_string();
    let setup = Setup::new(|a| a.md5_replies = vec![(403, reply)]);
    assert_ne!(setup.programs().await, []);
    assert_eq!(setup.server.count("/token"), 2);
}

/// `GetProgramsAsync_CacheHit_StillRefreshesArtwork`: artwork is asked for
/// again, its URLs carry the token in use, and neither is in the cache. Nor is
/// anything else that signs in.
#[tokio::test]
async fn artwork_is_asked_for_at_every_refresh_and_never_cached() {
    let setup = Setup::new(|a| {
        a.has_artwork = true;
        a.lineup_modified = Some("2026-09-14T00:00:00Z");
    });
    channels(&setup).await;
    for count in 1..=2 {
        let programs = setup.programs().await;
        for program in &programs {
            let url = program.image_url.as_deref();
            let expected = format!("{API_URL}/image/assets/p1_b.jpg?token=the-token");
            assert_eq!(url, Some(expected.as_str()));
        }
        assert_eq!(setup.server.count("/schedules"), 1);
        assert_eq!(setup.server.count("/metadata/programs/"), count);
        // An image Schedules Direct said does not exist is not offered again
        // for a cached day either.
        if count == 2 {
            let url = programs[0].image_url.clone().expect("image");
            let gone = br#"{"code":5000}"#;
            setup
                .sd
                .report_image_download_failure(&url, Some(404), gone);
            assert!(setup.programs().await.iter().all(|p| p.image_url.is_none()));
        }
    }

    let hash = ferrofin_common::extensions::sha1_hex(b"password");
    for file in ["schedules/20454.json.gz", "lineups/USA-OTA-90210.json.gz"] {
        let file = std::fs::File::open(setup.cache_path(file)).expect(file);
        let mut text = String::new();
        let mut gzip = flate2::read::GzDecoder::new(file);
        gzip.read_to_string(&mut text).expect("gzip");
        assert!(text.contains(STATION) || text.contains(FIRST), "{text}");
        for secret in ["token", "p1_b.jpg", "password", &hash, "\"user\""] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
    }
}

/// Artwork is asked for only for the airings whose images are going to be
/// pre-cached, those that end within two days.
#[tokio::test]
async fn artwork_is_asked_for_the_next_two_days_only() {
    let setup = Setup::new(|a| a.has_artwork = true);
    let start = Utc::now() + Duration::days(4);
    let end = start + Duration::days(1);
    let programs = setup.sd.get_programs(&info(), STATION, start, end).await;
    assert_ne!(programs.expect("read").expect("available"), []);
    assert_eq!(setup.server.count("/metadata/programs/"), 0);
}

/// `GetProgramDetails`: 5,000 ids to a request (`MaxProgramsPerRequest`).
#[tokio::test]
async fn programmes_are_asked_for_5000_at_a_time() {
    let setup = Setup::new(|_| {});
    let ids: Vec<String> = Vec::from_fn(5001, |i| format!("EP{i:012}"));
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let details = setup.sd.program_details(&info(), "the-token", &ids).await;
    assert_eq!(details.expect("details").len(), 5001);
    let sizes: Vec<_> = setup.server.sent("/programs");
    let sizes: Vec<_> = sizes
        .iter()
        .map(|ids| ids.as_array().map(Vec::len))
        .collect();
    assert_eq!(sizes, [Some(5000), Some(1)]);
}

/// The station's file holds the days of the last window and their programmes,
/// not what was before them, and not the cast.
#[tokio::test]
async fn days_that_left_the_window_leave_the_cache() {
    let setup = Setup::new(|a| a.second_program = true);
    setup.programs().await;
    let cached = setup.cached();
    let days: BTreeMap<String, Value> =
        serde_json::from_value(cached["days"].clone()).expect("days");
    assert_eq!(days.into_keys().collect::<Vec<_>>(), setup.dates());
    assert_eq!(
        cached["programs"].as_object().map(serde_json::Map::len),
        Some(2)
    );
    assert!(!cached.to_string().contains("Someone"), "{cached}");

    setup.server.set(|a| a.second_program = false);
    let start = Utc::now() + Duration::days(9);
    let programs = setup.sd.get_programs(&info(), STATION, start, start).await;
    programs.expect("read").expect("available");
    let cached = setup.cached();
    let days = cached["days"].as_object().expect("days");
    assert!(!days.contains_key(&setup.dates()[0]), "{cached}");
    assert_eq!(
        cached["programs"].as_object().map(serde_json::Map::len),
        Some(1)
    );
}

fn info_with_lineup() -> ListingsProviderInfo {
    ListingsProviderInfo {
        listings_id: Some(LINEUP.to_owned()),
        ..info()
    }
}

async fn channels(setup: &Setup) -> Option<Vec<super::SdChannel>> {
    let channels = setup.sd.get_channels(&info_with_lineup()).await;
    channels.expect("channels")
}

/// `GetChannels_UnchangedModifiedDate_ServesTheLineupFromCache` and
/// `GetChannels_NewerModifiedDate_DownloadsTheLineupAgain`. A lineup `/status`
/// gives no date for is always downloaded.
#[rstest]
#[case::unchanged(Some("2026-09-14T00:00:00Z"), Some("2026-09-14T00:00:00Z"), 1)]
#[case::newer(Some("2026-09-14T00:00:00Z"), Some("2026-09-15T00:00:00Z"), 2)]
#[case::no_date_any_more(Some("2026-09-14T00:00:00Z"), None, 2)]
#[case::never_a_date(None, None, 2)]
#[tokio::test]
async fn a_lineup_is_downloaded_when_its_date_changes(
    #[case] first: Option<&'static str>,
    #[case] second: Option<&'static str>,
    #[case] downloads: usize,
) {
    let mut setup = Setup::new(|a| a.lineup_modified = first);
    let before = channels(&setup).await;
    assert_eq!(before.as_ref().map(Vec::len), Some(1));

    // A restart is also what has the status read again.
    setup.server.set(|a| a.lineup_modified = second);
    setup.restart();
    assert_eq!(channels(&setup).await, before);
    assert_eq!(setup.server.count("/lineups/USA-OTA-90210"), downloads);
}

/// A lineup that came without a channel is not kept: it would leave the guide
/// without a station until its date changes.
#[tokio::test]
async fn an_empty_lineup_is_asked_for_again() {
    let setup = Setup::new(|a| {
        a.lineup_modified = Some("2026-09-14T00:00:00Z");
        a.empty_lineup = true;
    });
    assert_eq!(channels(&setup).await, Some(Vec::new()));
    setup.server.set(|a| a.empty_lineup = false);
    assert_eq!(channels(&setup).await.as_ref().map(Vec::len), Some(1));
}

/// `PruneStale`: listing the channels deletes what nothing wrote to for 30
/// days, and leaves a directory alone (upstream's cache has one per station).
#[tokio::test]
async fn cache_files_nothing_wrote_to_for_30_days_are_deleted() {
    let setup = Setup::new(|_| {});
    let day = std::time::Duration::from_hours(24);
    let schedules = setup.cache_path("schedules");
    std::fs::create_dir_all(schedules.join("10021")).expect("directory");
    for (name, age) in [("old", 31), ("recent", 29)] {
        let file = std::fs::File::create(schedules.join(name)).expect("file");
        let at = std::time::SystemTime::now() - day * age;
        file.set_modified(at).expect("mtime");
    }
    channels(&setup).await;
    let left = ["old", "recent", "10021"].map(|name| schedules.join(name).exists());
    assert_eq!(left, [false, true, true]);
}

/// Two ids never share a file, and none names one outside the cache.
#[tokio::test]
async fn an_id_names_one_file_inside_the_cache() {
    let setup = Setup::new(|_| {});
    let schedule = super::cache::StationSchedule::default();
    for id in ["A-1", "A_1", "../../A", "A/1", ".."] {
        setup.sd.cache_schedule(id, &schedule).await;
    }
    let files = std::fs::read_dir(setup.cache_path("schedules")).expect("directory");
    assert_eq!(files.count(), 5);
    assert_eq!(
        std::fs::read_dir(setup.dir.path()).expect("root").count(),
        1
    );
}
