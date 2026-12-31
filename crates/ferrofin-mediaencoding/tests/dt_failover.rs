//! DT-06/07/13 at the ownership and publication layer across real processes:
//! three pods are copies of this test binary against one disposable PostgreSQL
//! database and one shared directory. A scripted encoder writes each segment
//! into its generation, commits under the fence, and only then is it visible.
//! Time is injected with SQL expiry, never by waiting out a TTL. Without
//! `FERROFIN_TEST_DATABASE_URL` every test skips.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ferrofin_db::Database;
use ferrofin_db::cluster_transcodes::{self, PublishOutcome};
use ferrofin_db::postgres::PostgresSettings;
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_mediaencoding::transcoding::ownership::{
    ClaimOutcome, OwnedTranscode, TranscodeOwnership, job_for_output,
};

const POD: &str = "FERROFIN_DT_POD";
const SCENARIO: &str = "FERROFIN_DT_SCENARIO";
const OUTPUT: &str = "FERROFIN_DT_OUTPUT";
const ROOT: &str = "FERROFIN_DT_ROOT";
const HOST: &str = "FERROFIN_DT_HOST";
const PORT: &str = "FERROFIN_DT_PORT";
const USER: &str = "FERROFIN_DT_USER";
const DB: &str = "FERROFIN_DT_DB";
const PASS: &str = "FERROFIN_DT_PASS";
const TTL_MS: i64 = 60_000;
const PACE: Duration = Duration::from_millis(25);

fn test_name(function: &str) -> String {
    let module = module_path!();
    match module.split_once("::") {
        Some((_, rest)) => format!("{rest}::{function}"),
        // Integration tests are named by function alone.
        None => function.to_owned(),
    }
}

fn settings_from_env() -> PostgresSettings {
    let mut settings = PostgresSettings {
        host: std::env::var(HOST).expect("host"),
        port: Some(std::env::var(PORT).expect("port").parse().expect("port")),
        user: std::env::var(USER).expect("user"),
        name: std::env::var(DB).expect("db"),
        password: None,
        ssl_mode: None,
        ssl_root_cert: None,
    };
    let password = std::env::var(PASS).unwrap_or_default();
    if !password.is_empty() {
        settings.password = Some(ferrofin_model::secret::Secret::new(password));
    }
    settings
}

fn output_job(output: &str, root: &Path) -> ferrofin_db::cluster_transcodes::TranscodeJob {
    job_for_output(
        &root.join(format!("{output}.m3u8")),
        Some("dt-session"),
        Some("dt-device"),
        None,
        Some("dt-args"),
    )
    .expect("job")
}

async fn claim(ownership: &TranscodeOwnership, output: &str, root: &Path) -> OwnedTranscode {
    match ownership
        .claim(&output_job(output, root))
        .await
        .expect("claim")
    {
        ClaimOutcome::Acquired(owned) => owned,
        other => panic!("expected acquisition, got {other:?}"),
    }
}

fn write_result(root: &Path, pod: &str, text: &str) {
    let results = root.join("results");
    std::fs::create_dir_all(&results).expect("results dir");
    std::fs::write(results.join(format!("{pod}.txt")), text).expect("result");
}

async fn wait_for_path(path: &Path, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Writes each segment whole into the generation, commits it under the fence,
/// and returns the last committed index; `None` when the fence was lost.
async fn encode(
    owned: &OwnedTranscode,
    output: &str,
    range: std::ops::RangeInclusive<i64>,
    pace: Duration,
) -> Option<i64> {
    let staging = PathBuf::from(&owned.generation().staging_dir);
    std::fs::create_dir_all(&staging).expect("staging");
    let mut last = None;
    for index in range {
        let tmp = staging.join(format!("{output}{index}.ts.tmp"));
        let final_path = staging.join(format!("{output}{index}.ts"));
        std::fs::write(&tmp, format!("gen={} seg={index}\n", owned.token())).expect("write staged");
        std::fs::rename(&tmp, &final_path).expect("rename segment");
        match owned.publish_segment(index).await.expect("publish") {
            PublishOutcome::Published | PublishOutcome::Noop => last = Some(index),
            PublishOutcome::LostFence => return None,
        }
        tokio::time::sleep(pace).await;
    }
    last
}

async fn run_pod_if_child() -> bool {
    let Ok(pod) = std::env::var(POD) else {
        return false;
    };
    let scenario = std::env::var(SCENARIO).expect("scenario");
    let output = std::env::var(OUTPUT).expect("output");
    let root = PathBuf::from(std::env::var(ROOT).expect("root"));
    let db = Database::connect_postgres(&settings_from_env(), Some(2), Some(32))
        .await
        .expect("pod database");
    let ownership = TranscodeOwnership::new(db.clone(), &pod);
    let result = match scenario.as_str() {
        "owner" => {
            let owned = claim(&ownership, &output, &root).await;
            let last = encode(&owned, &output, 0..=100, PACE).await;
            format!("last={last:?}\n")
        }
        "successor" => {
            let owned = claim(&ownership, &output, &root).await;
            let start = owned.generation().run_start_segment;
            let fence = owned.token();
            let last = encode(&owned, &output, start..=start + 4, Duration::from_millis(5)).await;
            owned.finish_and_release("finished", None).await;
            format!("run_start={start} fence={fence} last={last:?}\n")
        }
        "zombie" => {
            let owned = claim(&ownership, &output, &root).await;
            let first = encode(&owned, &output, 0..=2, PACE).await;
            write_result(&root, &pod, &format!("first={first:?}\n"));
            let go = root.join("results").join("go");
            assert!(wait_for_path(&go, Duration::from_secs(30)).await, "go");
            let rest = encode(&owned, &output, 3..=20, PACE).await;
            format!("first={first:?} rest={rest:?}\n")
        }
        "handoff" => {
            let owned = claim(&ownership, &output, &root).await;
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            let last = encode(&owned, &output, 0..=5, Duration::from_millis(5)).await;
            assert_eq!(last, Some(5), "committed before handoff");
            terminate.recv().await;
            let mut conn = db.writer().acquire().await.expect("writer");
            assert!(
                cluster_transcodes::handoff(&mut conn, &output, &pod, owned.token(), 5, TTL_MS)
                    .await
                    .expect("handoff commit"),
                "handoff cursor committed under the fence"
            );
            write_result(&root, "pod-a", "handoff_committed\n");
            let release = root.join("results").join("release");
            assert!(
                wait_for_path(&release, Duration::from_secs(30)).await,
                "parent lets the release run"
            );
            assert!(
                cluster_transcodes::release(&mut conn, &output, &pod, owned.token())
                    .await
                    .expect("release"),
                "lease released after the handoff commit"
            );
            "released\n".to_owned()
        }
        other => panic!("unknown scenario {other}"),
    };
    write_result(&root, &pod, &result);
    true
}

struct PodGuard(std::process::Child);

impl PodGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }
    fn wait(&mut self, wait: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(status) = self.0.try_wait().expect("try_wait") {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for PodGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_pod(
    settings: &PostgresSettings,
    root: &Path,
    pod: &str,
    scenario: &str,
    output: &str,
    test: &str,
) -> PodGuard {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .arg("--exact")
        .arg(test)
        .arg("--nocapture")
        .env(POD, pod)
        .env(SCENARIO, scenario)
        .env(OUTPUT, output)
        .env(ROOT, root)
        .env(HOST, &settings.host)
        .env(PORT, settings.port.unwrap_or(5432).to_string())
        .env(USER, &settings.user)
        .env(DB, &settings.name)
        .env(
            PASS,
            settings
                .password
                .as_ref()
                .map_or("", ferrofin_model::secret::Secret::expose),
        )
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    PodGuard(command.spawn().expect("spawn pod"))
}

async fn wait_for_row(
    db: &Database,
    output: &str,
    what: &str,
    wanted: impl Fn(&cluster_transcodes::TranscodeJob) -> bool,
) -> cluster_transcodes::TranscodeJob {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let mut conn = db.writer().acquire().await.expect("writer");
            if let Some(row) = cluster_transcodes::by_id(&mut conn, output)
                .await
                .expect("row")
                && wanted(&row)
            {
                return row;
            }
            drop(conn);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("row never reached: {what}"))
}

async fn expire(db: &Database, output: &str) {
    let mut conn = db.writer().acquire().await.expect("writer");
    cluster_transcodes::expire_lease(&mut conn, output)
        .await
        .expect("expire");
}

fn signal(pid: u32, name: &str) {
    let status = std::process::Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .status()
        .expect("signal");
    assert!(status.success(), "kill -{name} {pid}");
}

fn read_result(root: &Path, pod: &str) -> String {
    let path = root.join("results").join(format!("{pod}.txt"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return text;
        }
        assert!(Instant::now() < deadline, "no result from {pod}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_generation_segment(
    row: &cluster_transcodes::TranscodeJob,
    output: &str,
    index: i64,
) -> String {
    std::fs::read_to_string(Path::new(&row.staging_dir).join(format!("{output}{index}.ts")))
        .expect("segment exists")
}

/// DT-06: SIGKILL the owner after N; the successor resumes at N+1, never
/// rewrites a published segment, and the gap stays within the budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dt_06_sigkill_failover_resumes_at_the_next_segment() {
    if run_pod_if_child().await {
        return;
    }
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test_db = server.migrated().await;
    let db = test_db.open().await;
    let root = tempfile::tempdir().expect("share");
    let output = format!("kill-{}", std::process::id());
    let test_id = test_name("dt_06_sigkill_failover_resumes_at_the_next_segment");
    let mut owner = spawn_pod(
        &test_db.settings,
        root.path(),
        "pod-a",
        "owner",
        &output,
        &test_id,
    );
    let dead = wait_for_row(&db, &output, "A committed four segments", |row| {
        row.completed_segment >= 4
    })
    .await;
    owner.0.kill().expect("SIGKILL");
    let _ = owner.wait(Duration::from_secs(10));
    let completed = dead.completed_segment;
    let old_fence = dead.fencing_token;
    expire(&db, &output).await;
    let started = Instant::now();
    let mut successor = spawn_pod(
        &test_db.settings,
        root.path(),
        "pod-b",
        "successor",
        &output,
        &test_id,
    );
    let status = successor
        .wait(Duration::from_secs(30))
        .expect("successor finished");
    assert!(status.success(), "successor: {status}");
    let result = read_result(root.path(), "pod-b");
    assert!(
        result.contains(&format!("run_start={}", completed + 1)),
        "{result}"
    );
    let row = cluster_transcodes::by_id(&mut db.writer().acquire().await.unwrap(), &output)
        .await
        .unwrap()
        .unwrap();
    assert!(row.fencing_token > old_fence);
    assert_eq!(row.completed_segment, completed + 5);
    for index in 0..=completed {
        let body = read_generation_segment(&dead, &output, index);
        assert_eq!(body, format!("gen={old_fence} seg={index}\n"));
    }
    for index in completed + 1..=completed + 5 {
        let body = read_generation_segment(&row, &output, index);
        assert_eq!(body, format!("gen={} seg={index}\n", row.fencing_token));
    }
    let gap = started.elapsed();
    eprintln!("DT-06 failover gap: {gap:?}");
    assert!(gap <= Duration::from_secs(5), "gap {gap:?}");
}

/// DT-02/DT-03: SIGSTOP the owner, expire its lease, let a successor take
/// over, then resume the zombie: its next fenced commit is rejected and its
/// old generation never becomes visible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dt_02_dt_03_sigstop_zombie_commit_is_fenced() {
    if run_pod_if_child().await {
        return;
    }
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test_db = server.migrated().await;
    let db = test_db.open().await;
    let root = tempfile::tempdir().expect("share");
    let output = format!("stop-{}", std::process::id());
    let test_id = test_name("dt_02_dt_03_sigstop_zombie_commit_is_fenced");
    let mut owner = spawn_pod(
        &test_db.settings,
        root.path(),
        "pod-a",
        "zombie",
        &output,
        &test_id,
    );
    assert!(
        wait_for_path(
            &root.path().join("results/pod-a.txt"),
            Duration::from_secs(30)
        )
        .await
    );
    signal(owner.id(), "STOP");
    let frozen = wait_for_row(&db, &output, "A committed", |row| {
        row.completed_segment >= 2
    })
    .await;
    let completed = frozen.completed_segment;
    let old_fence = frozen.fencing_token;
    expire(&db, &output).await;
    let mut successor = spawn_pod(
        &test_db.settings,
        root.path(),
        "pod-b",
        "successor",
        &output,
        &test_id,
    );
    let status = successor.wait(Duration::from_secs(30)).expect("successor");
    assert!(status.success());
    let result = read_result(root.path(), "pod-b");
    assert!(
        result.contains(&format!("run_start={}", completed + 1)),
        "{result}"
    );
    let mut go = root.path().join("results/go");
    std::fs::write(&go, b"").unwrap();
    signal(owner.id(), "CONT");
    let status = owner
        .wait(Duration::from_secs(30))
        .expect("zombie finished");
    assert!(status.success());
    let zombie_result = read_result(root.path(), "pod-a");
    assert!(zombie_result.contains("rest=None"), "{zombie_result}");
    let row = cluster_transcodes::by_id(&mut db.writer().acquire().await.unwrap(), &output)
        .await
        .unwrap()
        .unwrap();
    assert!(row.fencing_token > old_fence);
    assert_eq!(row.completed_segment, completed + 5);
    assert_eq!(
        read_generation_segment(&frozen, &output, completed),
        format!("gen={old_fence} seg={completed}\n")
    );
    for index in completed + 1..=completed + 5 {
        assert_eq!(
            read_generation_segment(&row, &output, index),
            format!("gen={} seg={index}\n", row.fencing_token)
        );
    }
    // The zombie's uncommitted segment 3 in its old generation is never what
    // the row points at; the successor's generation owns those numbers.
    let old_next = Path::new(&frozen.staging_dir).join(format!("{output}{}.ts", completed + 1));
    let _ = std::fs::remove_file(old_next);
    go.clear();
}

/// DT-13: SIGTERM commits the handoff cursor before releasing the lease; a
/// successor acquires at HandoffSegment + 1 with a higher fence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dt_13_sigterm_hands_off_before_releasing() {
    if run_pod_if_child().await {
        return;
    }
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let test_db = server.migrated().await;
    let db = test_db.open().await;
    let root = tempfile::tempdir().expect("share");
    let output = format!("handoff-{}", std::process::id());
    let test_id = test_name("dt_13_sigterm_hands_off_before_releasing");
    let mut owner = spawn_pod(
        &test_db.settings,
        root.path(),
        "pod-a",
        "handoff",
        &output,
        &test_id,
    );
    let ready = wait_for_row(&db, &output, "A committed five segments", |row| {
        row.completed_segment >= 5
    })
    .await;
    let old_fence = ready.fencing_token;
    signal(owner.id(), "TERM");
    assert!(
        wait_for_path(
            &root.path().join("results/pod-a.txt"),
            Duration::from_secs(10)
        )
        .await
    );
    let result = read_result(root.path(), "pod-a");
    // The cursor is committed while the row is still owned: the order proves
    // handoff happens before release (HA-11).
    assert!(result.contains("handoff_committed"), "{result}");
    let mut conn = db.writer().acquire().await.unwrap();
    let row = cluster_transcodes::by_id(&mut conn, &output)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "handoff");
    assert_eq!(row.owner_instance_id.as_deref(), Some("pod-a"));
    assert_eq!(row.handoff_segment, Some(5));
    assert_eq!(row.completed_segment, 5);
    drop(conn);
    std::fs::write(root.path().join("results/release"), b"").unwrap();
    let status = owner.wait(Duration::from_secs(10)).expect("owner exit");
    assert!(status.success(), "SIGTERM exit: {status}");
    assert!(
        read_result(root.path(), "pod-a").contains("released"),
        "released after handoff"
    );
    let mut successor = spawn_pod(
        &test_db.settings,
        root.path(),
        "pod-b",
        "successor",
        &output,
        &test_id,
    );
    let status = successor.wait(Duration::from_secs(30)).expect("successor");
    assert!(status.success());
    let result = read_result(root.path(), "pod-b");
    assert!(result.contains("run_start=6"), "{result}");
    assert!(
        result.contains(&format!("fence={}", old_fence + 1)),
        "{result}"
    );
    let row = cluster_transcodes::by_id(&mut db.writer().acquire().await.unwrap(), &output)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.completed_segment, 10);
    assert!(row.fencing_token > old_fence);
}
