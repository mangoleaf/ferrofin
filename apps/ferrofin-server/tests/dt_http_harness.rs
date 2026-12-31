//! Distributed transcode across three real `ferrofin-server` HTTP processes
//! (design section 6.5 / 12.1), sharing one disposable PostgreSQL database and
//! one transcode directory (the RWZ/RWX share): placement assigns a job to a
//! pod that can run it, the chosen pod starts the encoder from its durable
//! mailbox, any pod serves the committed segments, then the owner is killed and
//! another pod takes over at `CompletedSegment + 1` under a new generation.
//!
//! The encoder and prober are deterministic shell stubs (no real ffmpeg):
//! `ffmpeg` answers the boot capability probe and, for a transcode, writes
//! scripted segments into the generation directory named by its arguments;
//! `ffprobe` reports one scripted video/audio stream plus the version banner.
//! Needs only `FERROFIN_TEST_DATABASE_URL`; skips without it.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::sql;
use ferrofin_db::test_support::postgres::TestServer;
use serde_json::{Value, json};

#[path = "support/binary.rs"]
mod binary;
#[path = "support/boot.rs"]
mod boot;

const DEADLINE: Duration = Duration::from_secs(90);

#[allow(clippy::too_many_lines)] // the two shell stub scripts are one fixture
fn stub_tools(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let ffmpeg = dir.join("ffmpeg");
    let ffprobe = dir.join("ffprobe");
    let capability = r#"if [ "$2" = -filters ]; then cat <<'INNER'
Filters:
  T.. = Timeline support
 T.C scale             V->V       Scale the input video size.
 ... tonemapx          V->V       HDR to SDR tonemapping (SIMD).
 ... alphasrc          |->V       Provide an alpha channel source.
 ..C overlay_cuda      VV->V      Overlay one video on top of another using CUDA.
INNER
exit 0; fi
if [ "$2" = -encoders ]; then cat <<'INNER'
Encoders:
 A..... = Audio
 ------
 A....D aac                  AAC (Advanced Audio Coding)
 A....D libfdk_aac           Fraunhofer FDK AAC (codec aac)
 V....D libx264              libx264 H.264 / AVC
 V....D libx265              libx265 H.265 / HEVC
INNER
exit 0; fi
if [ "$2" = -decoders ]; then cat <<'INNER'
Decoders:
 V..... = Video
 ------
 V....D h264                 H.264
 V....D mpeg4                MPEG-4
 A....D aac                  AAC
INNER
exit 0; fi
if [ "$2" = -hwaccels ]; then printf 'Hardware acceleration methods:\nvaapi\n'; exit 0; fi
if [ "$2" = -muxers ]; then printf 'File formats:\n E matroska\n'; exit 0; fi
if [ "$2" = quiet ]; then if [ "$4" = +low_priority ]; then exit 1; else exit 0; fi; fi
if [ "$3" = filter=overlay_cuda ]; then printf 'Filter overlay_cuda\n alpha_format <int> ..FV..... alpha format\n'; exit 0; fi
if [ "$3" = bsf=hevc_metadata ]; then printf 'Bit stream filter hevc_metadata\n remove_dovi <boolean> Remove Dolby Vision metadata\n'; exit 0; fi"#;
    let ffmpeg_script = format!(
        r#"#!/bin/sh
{capability}
if [ "$1" = "-version" ]; then cat <<'INNER'
ffmpeg version 6.1.1 Copyright (c) 2000-2023 the FFmpeg developers
libavutil      58. 29.100
libavcodec     60. 31.102
libavformat    60. 16.100
libavdevice    60.  3.100
libavfilter     9. 12.100
libswscale      7.  5.100
libswresample   4. 12.100
INNER
exit 0; fi
seg=""; out=""; start=0; prev=""
for arg in "$@"; do
  if [ "$prev" = "-hls_segment_filename" ]; then seg="$arg"; fi
  if [ "$prev" = "-start_number" ]; then start="$arg"; fi
  prev="$arg"; out="$arg"
done
if [ -n "$seg" ]; then
  dir=$(dirname "$seg")
  base=$(basename "$seg")
  prefix=${{base%%%d*}}
  suffix=${{base#*%d}}
  mkdir -p "$dir"
  playlist="$out"
  printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n' > "$playlist.tmp"
  i=$start
  end=$((start+3))
  while [ "$i" -le "$end" ]; do
    f="$dir/$prefix$i$suffix"
    printf 'gen=%s seg=%s\n' "$(basename "$dir")" "$i" > "$f.tmp"
    mv "$f.tmp" "$f"
    printf '#EXTINF:6.0,\n%s\n' "$prefix$i$suffix" >> "$playlist.tmp"
    i=$((i+1))
    sleep 0.02
  done
  mv "$playlist.tmp" "$playlist"
  exec sleep 120
fi
exit 0
"#
    );
    let ffprobe_script = format!(
        r#"#!/bin/sh
{capability}
if [ "$1" = "-version" ]; then cat <<'INNER'
ffprobe version 6.1.1 Copyright (c) 2000-2023 the FFmpeg developers
libavutil      58. 29.100
libavcodec     60. 31.102
libavformat    60. 16.100
libavdevice    60.  3.100
libavfilter     9. 12.100
libswscale      7.  5.100
libswresample   4. 12.100
INNER
exit 0; fi
if [ "$1" = "-loglevel" ]; then exit 0; fi
cat <<'INNER'
{{"streams":[{{"index":0,"codec_type":"video","codec_name":"mpeg4","width":640,"height":360,"r_frame_rate":"25/1","avg_frame_rate":"25/1","bit_rate":"500000","pix_fmt":"yuv420p"}},{{"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"channel_layout":"stereo","sample_rate":"48000","bit_rate":"128000"}}],"format":{{"format_name":"matroska,webm","duration":"60.0","size":"4096","bit_rate":"600000"}}}}
INNER
"#
    );
    std::fs::write(&ffmpeg, ffmpeg_script).expect("ffmpeg stub");
    std::fs::write(&ffprobe, ffprobe_script).expect("ffprobe stub");
    for path in [&ffmpeg, &ffprobe] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    }
    (ffmpeg, ffprobe)
}

struct Pod {
    child: binary::Child,
    base: String,
    auth: String,
    client: reqwest::Client,
}

async fn status(client: &reqwest::Client, base: &str, path: &str) -> (u16, Value) {
    let response = client
        .get(format!("{base}{path}"))
        .send()
        .await
        .expect("answer");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn wait_ready(client: &reqwest::Client, base: &str, expected: u16) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let (ready, body) = status(client, base, "/health/ready").await;
        if ready == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{base}: ready {ready}, wanted {expected}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sign_in(client: &reqwest::Client, base: &str, client_header: &str) -> String {
    let response = client
        .post(format!("{base}/Users/AuthenticateByName"))
        .header("Authorization", client_header)
        .json(&json!({"Username": "admin", "Pw": ""}))
        .send()
        .await
        .expect("auth request");
    assert!(response.status().is_success(), "login at {base}");
    let body: Value = response.json().await.expect("auth json");
    let token = body["AccessToken"].as_str().expect("access token");
    format!("{client_header}, Token=\"{token}\"")
}

async fn start_pod(
    settings: &PostgresSettings,
    data_dir: &Path,
    shared_cache: &Path,
    ffmpeg: &Path,
    pod_name: &str,
) -> Pod {
    let port = boot::free_port();
    let mut command = binary::on_postgres(data_dir, settings);
    command
        .arg("--ffmpeg")
        .arg(ffmpeg)
        .env("FERROFIN_CACHE_DIR", shared_cache)
        .env("HOSTNAME", pod_name)
        .env("FERROFIN_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = binary::start_on(command, port);
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("client");
    wait_ready(&client, &base, 200).await;
    // Each pod presents its own DeviceId: the shared session table keys a
    // device's session, so signing in on all three with one DeviceId would
    // replace the earlier tokens.
    let client_header = format!(
        r#"MediaBrowser Client="dt-http-harness", Device="test", DeviceId="dt-http-{pod_name}", Version="1""#
    );
    let auth = sign_in(&client, &base, &client_header).await;
    Pod {
        child,
        base,
        auth,
        client,
    }
}

async fn get_bytes(pod: &Pod, path: &str, query: &str) -> reqwest::Response {
    pod.client
        .get(format!("{}{path}?{query}", pod.base))
        .header("Authorization", &pod.auth)
        .send()
        .await
        .expect("request")
}

async fn expire_pod_rows(db: &ferrofin_db::Database, pod_id: &str, output: &str) {
    let mut conn = db.writer().acquire().await.expect("writer");
    sql::query(
        r#"UPDATE "FerrofinInstances" SET "ExpiresAtMs" = ferrofin_now_ms() - 1
            WHERE "Id" = ?1"#,
    )
    .bind(pod_id)
    .execute(&mut conn)
    .await
    .expect("expire presence");
    sql::query(
        r#"UPDATE "FerrofinTranscodeJobs" SET "LeaseExpiresAtMs" = ferrofin_now_ms() - 1
            WHERE "OutputId" = ?1"#,
    )
    .bind(output)
    .execute(&mut conn)
    .await
    .expect("expire lease");
}

/// Three real server processes: placement (pod A has no free slot) assigns to
/// B/C, the chosen pod's mailbox worker starts its scripted encoder, any pod
/// serves committed segments, then the owner is SIGKILLed and the remaining pod
/// takes over at N+1 in a new generation.
#[allow(clippy::too_many_lines)] // one linear three-pod scenario
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dt_http_three_pods_placement_remote_start_serve_and_failover() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).expect("tools");
    let (ffmpeg, _ffprobe) = stub_tools(&tools);
    let shared_cache = root.join("shared-cache");
    std::fs::create_dir_all(&shared_cache).expect("shared cache");
    let media = root.join("media");
    std::fs::create_dir_all(&media).expect("media");
    std::fs::write(media.join("Clip (2020).mkv"), b"fixture media bytes").expect("media file");

    let mut a = start_pod(
        &database.settings,
        &root.join("data-a"),
        &shared_cache,
        &ffmpeg,
        "pod-a",
    )
    .await;
    let mut b = start_pod(
        &database.settings,
        &root.join("data-b"),
        &shared_cache,
        &ffmpeg,
        "pod-b",
    )
    .await;
    let mut c = start_pod(
        &database.settings,
        &root.join("data-c"),
        &shared_cache,
        &ffmpeg,
        "pod-c",
    )
    .await;
    let db = database.open().await;

    // Wait for all three presence rows, then make pod A full (0 slots) so the
    // deterministic placement must choose B or C.
    let deadline = Instant::now() + DEADLINE;
    let pod_ids: std::collections::HashMap<String, String> = loop {
        let mut conn = db.pool().acquire().await.expect("read");
        let rows: Vec<(String, Option<String>)> = sql::query_as(
            r#"SELECT "Id", "PodName" FROM "FerrofinInstances"
                WHERE "Role" = 'serving' AND "ExpiresAtMs" > ferrofin_now_ms()"#,
        )
        .fetch_all(&mut conn)
        .await
        .expect("presence");
        drop(conn);
        if rows.len() >= 3 {
            break rows
                .into_iter()
                .filter_map(|(id, name)| name.map(|name| (name, id)))
                .collect();
        }
        assert!(Instant::now() < deadline, "three pods never registered");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let pod_a_id = pod_ids.get("pod-a").expect("pod a id").clone();
    {
        let mut conn = db.writer().acquire().await.expect("writer");
        let caps: String =
            sql::query_scalar(r#"SELECT "Capabilities" FROM "FerrofinInstances" WHERE "Id" = ?1"#)
                .bind(&pod_a_id)
                .fetch_one(&mut conn)
                .await
                .expect("caps");
        let mut parsed: Value = serde_json::from_str(&caps).expect("caps json");
        parsed["max_jobs"] = json!(0);
        let caps = parsed.to_string();
        sql::query(
            r#"UPDATE "FerrofinInstances"
                  SET "Capabilities" = ?1, "MaxJobs" = 0
                WHERE "Id" = ?2"#,
        )
        .bind(&caps)
        .bind(&pod_a_id)
        .execute(&mut conn)
        .await
        .expect("make pod a full");
    }

    // One shared library on pod A (the database is shared by all pods).
    let options = json!({
        "PathInfos": [{"Path": media}],
        "EnableRealtimeMonitor": false,
        "EnableInternetProviders": false,
        "EnableChapterImageExtraction": false,
        "EnableTrickplayImageExtraction": false,
        "EnableSubtitlesInManifest": false,
        "TypeOptions": [{"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}]
    });
    let created = a
        .client
        .post(format!(
            "{}/Library/VirtualFolders?name=Movies&collectionType=movies&refreshLibrary=true",
            a.base
        ))
        .header("Authorization", &a.auth)
        .json(&json!({"LibraryOptions": options}))
        .send()
        .await
        .expect("create library");
    assert!(created.status().is_success(), "{}", created.status());
    let deadline = Instant::now() + DEADLINE;
    let (item, source) = loop {
        let response = a
            .client
            .get(format!(
                "{}/Items?Recursive=true&IncludeItemTypes=Movie&Fields=MediaSources",
                a.base
            ))
            .header("Authorization", &a.auth)
            .send()
            .await
            .expect("items");
        let status = response.status();
        let body = response.text().await.expect("items body");
        assert!(status.is_success(), "items status {status}: {body}");
        let items: Value = serde_json::from_str(&body).expect("items json");
        if let Some(movie) = items["Items"].as_array().and_then(|items| items.first())
            && movie["MediaSources"][0]["MediaStreams"]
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
        assert!(Instant::now() < deadline, "movie was not scanned: {items}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    let query = format!(
        "mediaSourceId={source}&videoCodec=h264&audioCodec=aac\
         &segmentContainer=ts&playSessionId=dt-http&deviceId=dt-http\
         &runtimeTicks=0&actualSegmentLengthTicks=30000000"
    );
    let segment_path = format!("/Videos/{item}/hls1/main/0.ts");
    let response = get_bytes(&a, &segment_path, &query).await;
    assert_eq!(response.status().as_u16(), 200);
    let body0 = response.bytes().await.expect("segment body").to_vec();
    let text0 = String::from_utf8_lossy(&body0);
    assert!(text0.contains("gen-0000000001 seg=0"), "{text0}");

    // The assignment chose pod B or C (never the full pod A). The owner's
    // publish loop commits the rest of the scripted 0..=3 segments shortly
    // after the first response; poll the row (never sleep a fixed time).
    let deadline = Instant::now() + Duration::from_secs(30);
    let (output_id, owner, fence, completed, request_json) = loop {
        let mut conn = db.writer().acquire().await.expect("writer");
        let row: (String, Option<String>, i64, i64, Option<String>) = sql::query_as(
            r#"SELECT "OutputId", "OwnerInstanceId", "FencingToken", "CompletedSegment", "RequestJson"
                FROM "FerrofinTranscodeJobs" WHERE "PlaySessionId" = 'dt-http'"#,
        )
        .fetch_one(&mut conn)
        .await
        .expect("job row");
        drop(conn);
        if row.3 >= 3 && row.4.is_none() {
            break row;
        }
        assert!(
            Instant::now() < deadline,
            "owner did not commit 0..=3: {row:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let owner_id = owner.expect("owner assigned");
    assert_ne!(owner_id, pod_a_id, "full pod A must not own the job");
    assert_eq!(fence, 1);
    assert_eq!(completed, 3);
    assert_eq!(request_json, None, "mailbox claimed by the chosen pod");
    let owner_name = pod_ids
        .iter()
        .find(|(_, id)| **id == owner_id)
        .map(|(name, _)| name.clone())
        .expect("owner name");
    assert!(
        owner_name == "pod-b" || owner_name == "pod-c",
        "{owner_name}"
    );

    // Any pod serves the committed segment from the share without spawning.
    for pod in [&b, &c] {
        let response = get_bytes(pod, &segment_path, &query).await;
        assert_eq!(response.status().as_u16(), 200);
        let body = response.bytes().await.expect("served body").to_vec();
        assert_eq!(body, body0, "{} serves the committed segment", pod.base);
    }

    // Kill the owner and inject its lease/presence expiry (no TTL wait).
    let owner_pod = if owner_name == "pod-b" {
        &mut b
    } else {
        &mut c
    };
    owner_pod.child.0.kill().expect("SIGKILL owner");
    let _ = owner_pod.child.0.wait();
    expire_pod_rows(&db, &owner_id, &output_id).await;

    // The weak pod A requests the next segment; placement assigns it to the
    // remaining capable pod, which starts generation 2 at CompletedSegment + 1.
    let next_path = format!("/Videos/{item}/hls1/main/4.ts");
    let response = get_bytes(&a, &next_path, &query).await;
    assert_eq!(response.status().as_u16(), 200);
    let body4 = response.bytes().await.expect("takeover segment").to_vec();
    let text4 = String::from_utf8_lossy(&body4);
    assert!(text4.contains("gen-0000000002 seg=4"), "{text4}");

    let mut conn = db.writer().acquire().await.expect("writer");
    let row: (i64, i64, Option<String>) = sql::query_as(
        r#"SELECT "FencingToken", "RunStartSegment", "OwnerInstanceId"
            FROM "FerrofinTranscodeJobs" WHERE "OutputId" = ?1"#,
    )
    .bind(&output_id)
    .fetch_one(&mut conn)
    .await
    .expect("row after takeover");
    drop(conn);
    assert_eq!(row.0, 2, "takeover bumps the fence");
    assert_eq!(row.1, 4, "resumes at CompletedSegment + 1");
    let new_owner = row.2.expect("new owner");
    assert_ne!(new_owner, owner_id);
    assert_ne!(new_owner, pod_a_id);

    // The old generation's committed segments remain readable from the share.
    let response = get_bytes(&a, &segment_path, &query).await;
    assert_eq!(response.status().as_u16(), 200);
    let old0 = response.bytes().await.expect("old segment").to_vec();
    assert!(
        String::from_utf8_lossy(&old0).contains("gen-0000000001 seg=0"),
        "old generation served"
    );

    // The killed owner is already reaped; terminate the survivors and wait.
    for pod in [&mut a, &mut b, &mut c] {
        let _ = pod.child.0.kill();
        let _ = pod.child.0.wait();
    }
}
