//! HA lifecycle and transcode ownership against a real PostgreSQL (HA-10,
//! HA-11, HA-19): two server instances share one database through a TCP proxy
//! that can stop forwarding; readiness reflects the database, the schema
//! compatibility level and the role; and, ignored unless asked for, a real
//! ffmpeg transcode hands its ownership off on SIGTERM.
//!
//! ```bash
//! FERROFIN_TEST_DATABASE_URL=postgres://… cargo test -p ferrofin-server --test ha_lifecycle
//! cargo test -p ferrofin-server --test ha_lifecycle -- --include-ignored
//! ```

use std::path::Path;
use std::time::{Duration, Instant};

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::sql;
use ferrofin_db::test_support::postgres::TestServer;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[path = "support/binary.rs"]
mod binary;
#[path = "support/boot.rs"]
mod boot;

const CLIENT: &str =
    r#"MediaBrowser Client="ha-lifecycle", Device="test", DeviceId="ha-lifecycle", Version="1""#;
const DEADLINE: Duration = Duration::from_secs(60);

/// `(State, OwnerInstanceId, CompletedSegment, HandoffSegment, FencingToken, OutputId)`.
type HandedOffRow = (String, Option<String>, i64, Option<i64>, i64, String);

/// What stands between a server and its database: forwards TCP until `down`.
struct Proxy {
    port: u16,
    upstream: String,
    running: Option<tokio::task::JoinHandle<()>>,
}

impl Proxy {
    async fn before(database: &PostgresSettings) -> (Self, PostgresSettings) {
        let mut proxy = Self {
            port: boot::free_port(),
            upstream: format!("{}:{}", database.host, database.port.expect("set")),
            running: None,
        };
        proxy.up().await;
        let settings = PostgresSettings {
            host: "127.0.0.1".to_owned(),
            port: Some(proxy.port),
            ..database.clone()
        };
        (proxy, settings)
    }

    async fn up(&mut self) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port))
            .await
            .expect("bind proxy");
        let upstream = self.upstream.clone();
        self.running = Some(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let server = tokio::net::TcpStream::connect(&upstream).await;
                let (mut from_client, mut to_client) = client.into_split();
                let (mut from_server, mut to_server) = server.expect("database").into_split();
                connections.spawn(async move {
                    tokio::select! {
                        () = pass(&mut from_client, &mut to_server) => {}
                        () = pass(&mut from_server, &mut to_client) => {}
                    }
                });
            }
        }));
    }

    async fn down(&mut self) {
        let running = self.running.take().expect("proxy up");
        running.abort();
        let _ = running.await;
    }
}

async fn pass(from: &mut tokio::net::tcp::OwnedReadHalf, to: &mut tokio::net::tcp::OwnedWriteHalf) {
    let mut buffer = vec![0; 1 << 16];
    while let Ok(read @ 1..) = from.read(&mut buffer).await {
        if to.write_all(&buffer[..read]).await.is_err() {
            return;
        }
    }
}

async fn start_binary(
    client: &reqwest::Client,
    root: &Path,
    database: &PostgresSettings,
) -> (binary::Child, String, String) {
    let port = boot::free_port();
    let command = binary::on_postgres(root, database);
    let child = binary::start_on(command, port);
    let base = format!("http://127.0.0.1:{port}");
    wait_ready(client, &base, 200).await;
    let token = sign_in(client, &base).await;
    (child, base, token)
}

async fn status(client: &reqwest::Client, base: &str, path: &str) -> (u16, Value) {
    let response = client
        .get(format!("{base}{path}"))
        .send()
        .await
        .expect("an answer");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn wait_ready(client: &reqwest::Client, base: &str, expected: u16) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let (ready, body) = status(client, base, "/health/ready").await;
        let (live, _) = status(client, base, "/health/live").await;
        assert_eq!(live, 200, "{base}: liveness must stay 200");
        if ready == expected {
            if expected == 503 {
                assert_ne!(body["failing"], json!([]));
            }
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{base}: ready {ready}, wanted {expected}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sign_in(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/Users/AuthenticateByName"))
        .header("Authorization", CLIENT)
        .json(&json!({"Username": "admin", "Pw": ""}))
        .send()
        .await
        .expect("auth request");
    let body: Value = response.json().await.expect("auth json");
    let token = body["AccessToken"].as_str().expect("access token");
    format!("{CLIENT}, Token=\"{token}\"")
}

/// `HA-10` and `HA-19` on two server instances sharing one database: role and
/// schema readiness, schema mismatch refusal, a PostgreSQL outage through the
/// proxy (live 200, ready 503, typed failure body, same processes) and recovery
/// without a restart, sessions still served.
#[allow(clippy::too_many_lines)] // one linear outage and recovery scenario
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ha_10_and_ha_19_readiness_and_outage_recover_on_two_servers() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let (mut proxy, settings) = Proxy::before(&database.settings).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("client");
    let root_a = tempfile::tempdir().expect("root a");
    let root_b = tempfile::tempdir().expect("root b");
    let (child_a, base_a, token_a) = start_binary(&client, root_a.path(), &settings).await;
    let (child_b, base_b, token_b) = start_binary(&client, root_b.path(), &settings).await;
    let pid_a = child_a.0.id();
    let pid_b = child_b.0.id();

    // Both pods registered presence with the Serving role (HA-10).
    let db = database.open().await;
    let deadline = Instant::now() + DEADLINE;
    loop {
        let mut connection = db.pool().acquire().await.expect("read");
        let serving: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "FerrofinInstances"
                WHERE "Role" = 'serving' AND "ExpiresAtMs" > ferrofin_now_ms()"#,
        )
        .fetch_one(&mut connection)
        .await
        .expect("presence count");
        drop(connection);
        if serving >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "both pods never registered as serving"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // DT-04/DT-10: each pod recorded its probed transcode capabilities and slot
    // caps in its presence row at boot.
    let mut connection = db.pool().acquire().await.expect("read");
    let with_capabilities: i64 = sql::query_scalar(
        r#"SELECT COUNT(*) FROM "FerrofinInstances"
            WHERE "Role" = 'serving' AND "MaxJobs" >= 1
              AND "Capabilities" LIKE '%"encoders"%'"#,
    )
    .fetch_one(&mut connection)
    .await
    .expect("capabilities count");
    drop(connection);
    assert_eq!(
        with_capabilities, 2,
        "both serving pods recorded their capability probe at boot"
    );

    // A schema level outside this binary's range makes both unready, restored
    // without a restart.
    db.meta_set("SchemaCompatLevel", "2")
        .await
        .expect("bump schema level");
    for base in [&base_a, &base_b] {
        wait_ready(&client, base, 503).await;
        let (_, body) = status(&client, base, "/health/ready").await;
        assert!(
            body["failing"]
                .as_array()
                .is_some_and(|names| names.iter().any(|name| name == "schema")),
            "{base}: schema mismatch not reported: {body}"
        );
    }
    db.meta_set("SchemaCompatLevel", "1")
        .await
        .expect("restore schema level");
    for base in [&base_a, &base_b] {
        wait_ready(&client, base, 200).await;
    }

    // The PostgreSQL outage: live 200, ready 503 with the database failing,
    // typed JSON, same processes (no restart).
    proxy.down().await;
    for base in [&base_a, &base_b] {
        wait_ready(&client, base, 503).await;
        let (live, _) = status(&client, base, "/health/live").await;
        assert_eq!(
            live, 200,
            "{base}: liveness must not depend on the database"
        );
        let (_, body) = status(&client, base, "/health/ready").await;
        assert!(
            body["failing"]
                .as_array()
                .is_some_and(|names| names.iter().any(|name| name == "database")),
            "{base}: database outage not reported as typed failure: {body}"
        );
    }
    // The API process still answers a normal request during the outage (a
    // public endpoint reads no database), while readiness reports the typed
    // 503 above; no panic or dropped listener.
    let outage = client
        .get(format!("{base_a}/System/Info/Public"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .expect("API answered during outage");
    assert_eq!(outage.status().as_u16(), 200);
    let body: Value = outage.json().await.expect("JSON body");
    assert!(body.is_object(), "API body is typed JSON: {body}");
    let mut child_a = child_a;
    let mut child_b = child_b;
    assert_eq!(
        child_a.0.id(),
        pid_a,
        "server A did not restart during the outage"
    );
    assert_eq!(
        child_b.0.id(),
        pid_b,
        "server B did not restart during the outage"
    );
    assert!(child_a.0.try_wait().expect("status").is_none());
    assert!(child_b.0.try_wait().expect("status").is_none());

    // Restore: both ready again without a restart, and the pre-outage session
    // still serves its server.
    proxy.up().await;
    for base in [&base_a, &base_b] {
        wait_ready(&client, base, 200).await;
    }
    let info = client
        .get(format!("{base_a}/System/Info"))
        .header("Authorization", &token_a)
        .send()
        .await
        .expect("info after recovery");
    assert_eq!(info.status().as_u16(), 200);
    let info: Value = info.json().await.expect("info json");
    assert!(info["Version"].is_string());
    let b_info = client
        .get(format!("{base_b}/System/Info"))
        .header("Authorization", &token_b)
        .send()
        .await
        .expect("info after recovery b");
    assert_eq!(b_info.status().as_u16(), 200);
    assert_eq!(child_a.0.id(), pid_a, "server A restarted after recovery");
    assert_eq!(child_b.0.id(), pid_b, "server B restarted after recovery");

    binary::stop(child_a);
    binary::stop(child_b);
}

fn tools() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let tool = |name: &str| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    };
    Some((tool("ffmpeg")?, tool("ffprobe")?))
}

fn generate_movie(ffmpeg: &Path, folder: &Path) {
    std::fs::create_dir_all(folder).expect("media folder");
    let status = std::process::Command::new(ffmpeg)
        .args(["-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=s=320x180:r=10:d=180"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=180"])
        .args(["-map", "0:v", "-map", "1:a"])
        .args(["-c:v", "mpeg4", "-g", "50", "-c:a", "ac3"])
        .arg(folder.join("Movie (2020).mkv"))
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "generating the movie");
}

async fn send(
    client: &reqwest::Client,
    base: &str,
    auth: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
) -> Vec<u8> {
    let mut request = client
        .request(method, format!("{base}{path}"))
        .header("Authorization", auth);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.send().await.expect("request");
    assert!(
        response.status().is_success(),
        "{path}: {}",
        response.status()
    );
    response.bytes().await.expect("body").to_vec()
}

/// `HA-11` with a real ffmpeg and a real server process: an active HLS
/// transcode is handed off on SIGTERM (handoff cursor committed before the
/// lease is released), so a successor can resume at `CompletedSegment + 1`.
#[cfg(unix)]
#[allow(clippy::too_many_lines)] // one linear real-server transcode handoff scenario
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs the real ffmpeg server process; run with --include-ignored"]
async fn ha_11_sigterm_hands_off_a_real_transcode_before_releasing_its_lease() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let Some((ffmpeg, _ffprobe)) = tools() else {
        eprintln!("skipped: ffmpeg/ffprobe not on PATH");
        return;
    };
    let database = server.migrated().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let movies = root.join("media");
    generate_movie(&ffmpeg, &movies.join("Movie (2020)"));

    let port = boot::free_port();
    let command = binary::on_postgres(&root.join("data"), &database.settings);
    let child = binary::start_on(command, port);
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("client");
    let auth = sign_in(&client, &base).await;
    let options = json!({
        "PathInfos": [{"Path": movies}],
        "EnableRealtimeMonitor": false,
        "EnableInternetProviders": false,
        "EnableChapterImageExtraction": false,
        "EnableTrickplayImageExtraction": false,
        "TypeOptions": [{"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}]
    });
    send(
        &client,
        &base,
        &auth,
        reqwest::Method::POST,
        "/Library/VirtualFolders?name=Movies&collectionType=movies&refreshLibrary=true",
        Some(&json!({"LibraryOptions": options})),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(120);
    let (item, source) = loop {
        let bytes = send(
            &client,
            &base,
            &auth,
            reqwest::Method::GET,
            "/Items?Recursive=true&IncludeItemTypes=Movie&Fields=MediaSources",
            None,
        )
        .await;
        let items: Value = serde_json::from_slice(&bytes).expect("items json");
        let movie = &items["Items"][0];
        if movie["MediaSources"][0]["MediaStreams"]
            .as_array()
            .is_some_and(|streams| !streams.is_empty())
        {
            break (
                movie["Id"].as_str().expect("item id").to_owned(),
                movie["MediaSources"][0]["Id"]
                    .as_str()
                    .expect("source id")
                    .to_owned(),
            );
        }
        assert!(
            Instant::now() < deadline,
            "the movie was not scanned: {items}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    let query = format!(
        "mediaSourceId={source}&videoCodec=h264&audioCodec=ac3\
         &segmentContainer=ts&playSessionId=ha-11-live\
         &runtimeTicks=0&actualSegmentLengthTicks=30000000"
    );
    let segment = send(
        &client,
        &base,
        &auth,
        reqwest::Method::GET,
        &format!("/Videos/{item}/hls1/main/0.ts?{query}"),
        None,
    )
    .await;
    assert!(!segment.is_empty(), "the source produced a segment");

    let db = database.open().await;
    let running = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let mut connection = db.pool().acquire().await.expect("read");
            let owner: Option<Option<String>> = sql::query_scalar(
                r#"SELECT "OwnerInstanceId" FROM "FerrofinTranscodeJobs"
                    WHERE "PlaySessionId" = 'ha-11-live'"#,
            )
            .fetch_optional(&mut connection)
            .await
            .expect("row");
            drop(connection);
            if owner.flatten().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        running.is_ok(),
        "the transcode never claimed its ownership row"
    );

    binary::stop(child);
    let handed_off = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let mut connection = db.pool().acquire().await.expect("read");
            let row: Option<HandedOffRow> = sql::query_as(
                r#"SELECT "State", "OwnerInstanceId", "CompletedSegment", "HandoffSegment",
                              "FencingToken", "OutputId"
                        FROM "FerrofinTranscodeJobs"
                        WHERE "PlaySessionId" = 'ha-11-live'"#,
            )
            .fetch_optional(&mut connection)
            .await
            .expect("row");
            drop(connection);
            if let Some((state, owner, segment, handoff, fence, output_id)) = row
                && state == "handoff"
                && owner.is_none()
            {
                return (segment, handoff, fence, output_id);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the handoff was committed and the lease released");
    let (handed_off, handoff_segment, fence, output_id) = handed_off;
    assert!(handed_off >= 0, "the handoff records the last segment");
    assert_eq!(handoff_segment, Some(handed_off));

    // DT-13: a successor acquires the handed-off output immediately and resumes
    // at HandoffSegment + 1 with a higher fence.
    let db_handle = database.open().await;
    let mut connection = db_handle.writer().acquire().await.expect("writer");
    let taken = ferrofin_db::cluster_transcodes::acquire(
        &mut connection,
        &ferrofin_db::cluster_transcodes::TranscodeJob {
            output_id,
            staging_dir: String::new(),
            playlist_path: String::new(),
            ..ferrofin_db::cluster_transcodes::TranscodeJob::default()
        },
        "successor-pod",
        60_000,
    )
    .await
    .expect("acquire")
    .expect("the handed-off row is acquired at once");
    assert!(taken.fence > fence);
    assert_eq!(taken.run_start_segment, handed_off + 1);
}
