//! In-process restart: `POST /System/Restart` drains the server and re-creates
//! the host inside the same process (Jellyfin's `Program.Main`
//! `do { … } while (_restartOnShutdown)`), so a container survives a restart
//! without a supervisor; `POST /System/Shutdown` makes `run` return.

use std::time::Duration;

use ferrofin_server::config::{Cli, Config, OFFLINE_PROVIDER_URL, ProviderEndpoints};

#[cfg(unix)]
#[path = "support/binary.rs"]
mod binary;
#[path = "support/boot.rs"]
mod boot;

use boot::{STARTUP_DEADLINE, free_port, is_up, spawn_server, spawn_server_with, unique_name};

const ADMIN_USER: &str = "restart-admin";
const ADMIN_PASSWORD: &str = "restart-pw";
const CLIENT: &str =
    r#"MediaBrowser Client="restart-test", Device="test", DeviceId="restart-test", Version="1""#;

/// Ceiling for a single request, here only to turn a genuine hang into a
/// failure rather than a stalled job — it is not a latency assertion.
///
/// It has to be generous: `/Users/AuthenticateByName` runs Jellyfin's
/// 210 000-iteration PBKDF2-HMAC-SHA512 (`ferrofin_common::cryptography`), and
/// an unoptimized test build pays that in seconds. Seeding the same password at
/// startup was measured at ~13s on CI with the suite running in parallel, and a
/// verify costs the same, so a low ceiling here fails the run on a busy machine
/// instead of catching a bug. Do not tighten this to "something reasonable".
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

/// How long a set-up server gets to refuse a boot without its database. The
/// refusal comes before the database, ffmpeg or the listener are touched, so
/// it is quick; the bound only turns a regression that serves instead into a
/// failure rather than a test that never ends.
const REFUSAL_DEADLINE: Duration = Duration::from_mins(1);

/// Serializes the tests that create a backup.
///
/// `POST /Backup/Create` holds a process-global single permit
/// (`BACKUP_IN_FLIGHT`, which bounds concurrent backups' memory), and a
/// caller that loses the race gets `503`. `nextest` gives each test its own
/// process and hides that; plain `cargo test` runs these servers as threads
/// in one process, where the second backup is refused.
static BACKUP_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Waits until a new lifetime of this test's server answers on `base`.
///
/// A restart cannot be watched as a down-window: the startup server binds the
/// new lifetime's listener first, so the port is closed for a few milliseconds
/// at most and a poll can miss it. The lifecycle flags tell the lifetimes apart
/// instead. The restart and restore endpoints mark the old lifetime shutting
/// down before they answer (`IsShuttingDown`), and every lifetime starts with
/// it and `HasPendingRestart` clear, so only the new one can name this server
/// with neither set. A refused connection, the startup server's `503` and the
/// old lifetime still draining all mean "not yet".
async fn wait_for_new_lifetime(client: &reqwest::Client, base: &str, name: &str, token: &str) {
    let deadline = std::time::Instant::now() + STARTUP_DEADLINE;
    let mut last = String::from("no answer");
    while std::time::Instant::now() < deadline {
        match system_info(client, base, token).await {
            Ok(info)
                if info["ServerName"] == name
                    && info["HasPendingRestart"] == false
                    && info["IsShuttingDown"] == false =>
            {
                return;
            }
            Ok(info) => {
                last = format!(
                    "ServerName {}, HasPendingRestart {}, IsShuttingDown {}",
                    info["ServerName"], info["HasPendingRestart"], info["IsShuttingDown"]
                );
            }
            Err(error) => last = error,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no new lifetime of the server answered; last answer: {last}");
}

/// `GET /System/Info`, or why there was nothing to read.
async fn system_info(
    client: &reqwest::Client,
    base: &str,
    token: &str,
) -> Result<serde_json::Value, String> {
    let response = client
        .get(format!("{base}/System/Info"))
        .header("Authorization", format!("{CLIENT}, Token=\"{token}\""))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(response.status().to_string());
    }
    response.json().await.map_err(|error| error.to_string())
}

async fn token(client: &reqwest::Client, base: &str) -> String {
    let body: serde_json::Value = client
        .post(format!("{base}/Users/AuthenticateByName"))
        .header("Authorization", CLIENT)
        .json(&serde_json::json!({"Username": ADMIN_USER, "Pw": ADMIN_PASSWORD}))
        .send()
        .await
        .expect("auth request")
        .json()
        .await
        .expect("auth json");
    body["AccessToken"]
        .as_str()
        .expect("access token")
        .to_owned()
}

async fn post(client: &reqwest::Client, base: &str, path: &str, token: &str) -> u16 {
    client
        .post(format!("{base}{path}"))
        .header("Authorization", format!("{CLIENT}, Token=\"{token}\""))
        .send()
        .await
        .expect("request")
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_recreates_the_host_in_process_and_shutdown_exits() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let discovery_addr = std::net::UdpSocket::bind("127.0.0.1:0")
        .expect("reserve discovery endpoint")
        .local_addr()
        .expect("discovery address");
    let (server, base, config) = spawn_server(&client, |port| Config {
        server_name: "ferrofin-restart".to_owned(),
        discovery_bind_addr: Some(discovery_addr),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        // The Prometheus pipeline is process-global: it must survive the restart.
        enable_metrics: Some(true),
        ..Config::test_stub(tmp.path())
    })
    .await;
    let name = config.server_name;
    let metrics = |client: &reqwest::Client| {
        let url = format!("{base}/metrics");
        let client = client.clone();
        async move {
            client
                .get(url)
                .send()
                .await
                .expect("metrics request")
                .status()
                .as_u16()
        }
    };
    assert_eq!(metrics(&client).await, 200);
    let discovered = discover(discovery_addr).await;
    assert_eq!(discovered["Address"], base);
    assert_eq!(discovered["Name"], name);
    let public: serde_json::Value = client
        .get(format!("{base}/System/Info/Public"))
        .send()
        .await
        .expect("public info")
        .json()
        .await
        .expect("public JSON");
    assert_eq!(discovered["Id"], public["Id"]);
    assert!(discovered["EndpointAddress"].is_null());

    // Restart: the listener goes away and comes back while `run` keeps running.
    let tok = token(&client, &base).await;
    let configuration = prepare_dashboard_restart(&client, &base, &tok).await;
    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    wait_for_new_lifetime(&client, &base, &name, &tok).await;
    assert!(!server.is_finished(), "a restart must not exit the process");
    assert_dashboard_restarted(&client, &base, &tok, &configuration).await;
    assert_eq!(metrics(&client).await, 200, "/metrics survives the restart");
    assert_eq!(
        discover(discovery_addr).await,
        discovered,
        "discovery survives restart with stable identity"
    );

    // The toggle is persisted immediately, but the current socket remains active
    // until the next lifetime, exactly like Jellyfin's hosted service.
    let status = client
        .post(format!("{base}/System/Configuration/network"))
        .header("Authorization", format!("{CLIENT}, Token=\"{tok}\""))
        .json(&serde_json::json!({"AutoDiscovery": false}))
        .send()
        .await
        .expect("disable discovery")
        .status();
    assert!(status.is_success());
    assert_eq!(discover(discovery_addr).await, discovered);
    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    wait_for_new_lifetime(&client, &base, &name, &tok).await;
    let released = std::net::UdpSocket::bind(discovery_addr)
        .expect("disabled lifetime does not bind discovery");
    drop(released);

    // Shutdown: `run` returns.
    let tok = token(&client, &base).await;
    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    let outcome = tokio::time::timeout(
        Duration::from_mins(1),
        tokio::task::spawn_blocking(move || server.join()),
    )
    .await
    .expect("run returns after shutdown")
    .expect("join task")
    .expect("server thread did not panic");
    outcome.expect("run exits cleanly");
    assert!(
        !is_up(&client, &base, &name).await,
        "shutdown leaves nothing listening"
    );
}

/// How many file watchers of this process watch `folder`.
#[cfg(target_os = "linux")]
fn watchers_of(folder: &std::path::Path) -> usize {
    use std::os::unix::fs::MetadataExt as _;
    let inode = std::fs::metadata(folder).expect("the folder").ino();
    let watch = format!(" ino:{inode:x} ");
    let files = std::fs::read_dir("/proc/self/fdinfo").expect("fdinfo");
    files
        .filter_map(|file| std::fs::read_to_string(file.ok()?.path()).ok())
        .filter(|info| {
            info.lines()
                .any(|line| line.starts_with("inotify ") && line.contains(&watch))
        })
        .count()
}

/// A lifetime that has ended watches no library any more. What it left would
/// count towards the system's limit of watches, once more for every restart.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_lifetime_watches_no_library() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let films = tmp.path().join("films");
    std::fs::create_dir(&films).expect("library folder");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (server, base, config) = spawn_server(&client, |port| Config {
        server_name: "ferrofin-watches".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(&tmp.path().join("data"))
    })
    .await;
    // Each lifetime watches it once it has started, in the background.
    let watched = async || {
        let deadline = std::time::Instant::now() + STARTUP_DEADLINE;
        while watchers_of(&films) == 0 {
            assert!(std::time::Instant::now() < deadline, "never watched");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let tok = token(&client, &base).await;
    let add = format!(
        "/Library/VirtualFolders?name=Films&paths={}",
        films.display()
    );
    let options = serde_json::json!({"LibraryOptions": {"EnableRealtimeMonitor": true}});
    let (status, _) = post_json(&client, &base, &add, &tok, &options).await;
    assert_eq!(status, 204);
    watched().await;
    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    wait_for_new_lifetime(&client, &base, &config.server_name, &tok).await;
    watched().await;
    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
    assert_eq!(watchers_of(&films), 0, "still watched after the shutdown");
}

/// A client side of the session WebSocket.
type ClientSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Opens `token`'s session socket and waits for its `ForceKeepAlive` greeting,
/// so its session is registered before the caller stops the server.
async fn open_session_socket(base: &str, token: &str) -> ClientSocket {
    let url = format!("{}/socket?ApiKey={token}", base.replacen("http", "ws", 1));
    let (mut socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("socket opens");
    message_types(&mut socket, Some("ForceKeepAlive")).await;
    socket
}

/// The `MessageType` of every text frame `socket` receives, until one of type
/// `until` arrives or, with `None`, until the server closes the socket.
async fn message_types(socket: &mut ClientSocket, until: Option<&str>) -> Vec<String> {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let mut seen = Vec::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .unwrap_or_else(|_| panic!("no frame in time; saw {seen:?}"));
        match frame {
            Some(Ok(Message::Text(text))) => {
                let json: serde_json::Value = serde_json::from_str(&text).expect("json frame");
                let kind = json["MessageType"].as_str().unwrap_or_default().to_owned();
                let done = until == Some(kind.as_str());
                seen.push(kind);
                if done {
                    return seen;
                }
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => {
                assert!(until.is_none(), "closed before {until:?}; saw {seen:?}");
                return seen;
            }
            Some(Ok(_)) => {}
        }
    }
}

/// gl-1123: connected clients are told whether the server comes back, as
/// `SessionManager.OnApplicationStopping` tells them from `ShouldRestart`:
/// `ServerRestarting` for `POST /System/Restart` (a backup restore restarts
/// through the same call) and `ServerShuttingDown` for `POST /System/Shutdown`.
///
/// shortcut: `close_all_sockets` is process-global, so under plain `cargo test`
/// another test's drain can close this socket before its push; nextest runs each
/// test in its own process. Serialize the draining tests if plain `cargo test`
/// must pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connected_clients_are_told_a_restart_apart_from_a_shutdown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (server, base, config) = spawn_server(&client, |port| Config {
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(tmp.path())
    })
    .await;
    let tok = token(&client, &base).await;

    let mut socket = open_session_socket(&base, &tok).await;
    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    let pushed = message_types(&mut socket, None).await;
    assert!(
        pushed.iter().any(|t| t == "ServerRestarting")
            && !pushed.iter().any(|t| t == "ServerShuttingDown"),
        "a restart pushes ServerRestarting; pushed {pushed:?}"
    );

    wait_for_new_lifetime(&client, &base, &config.server_name, &tok).await;
    let mut socket = open_session_socket(&base, &tok).await;
    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    let pushed = message_types(&mut socket, None).await;
    assert!(
        pushed.iter().any(|t| t == "ServerShuttingDown")
            && !pushed.iter().any(|t| t == "ServerRestarting"),
        "a shutdown pushes ServerShuttingDown; pushed {pushed:?}"
    );
    tokio::time::timeout(
        Duration::from_mins(1),
        tokio::task::spawn_blocking(move || server.join()),
    )
    .await
    .expect("run returns after shutdown")
    .expect("join task")
    .expect("server thread did not panic")
    .expect("run exits cleanly");
}

/// No environment variables: what the test's own environment holds
/// (`FERROFIN_SERVER_NAME`, say) must not override its `config.toml`.
fn no_vars(_: &str) -> Option<String> {
    None
}

/// `POST /System/Restart` loads the configuration again when the server runs
/// as the binary runs it (`main` hands [`ferrofin_server::run_reloading`] a
/// `Config::load` of its own command line; here against no environment
/// variables, [`no_vars`]): a changed `config.toml` applies in
/// the new lifetime, and one that no longer loads leaves the configuration
/// the server was running in place instead of stopping it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_loads_config_toml_again_and_keeps_the_last_one_that_loaded() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    // Found through `--data-dir`, as `{data_dir}/config.toml`.
    let config_file = data_dir.join("config.toml");
    let write_config = |server_name: &str| {
        std::fs::write(
            &config_file,
            format!(
                "server_name = {server_name:?}\nadmin_user = {ADMIN_USER:?}\n\
                 admin_password = {ADMIN_PASSWORD:?}\n\
                 musicbrainz_base_url = {OFFLINE_PROVIDER_URL:?}\n\
                 studios_repo_url = {OFFLINE_PROVIDER_URL:?}\n"
            ),
        )
        .expect("write config.toml");
    };
    write_config("ferrofin-reload");
    let cli = move |port: u16| Cli {
        data_dir: Some(data_dir.clone()),
        bind_addr: Some("127.0.0.1".to_owned()),
        port: Some(port),
        ..Cli::default()
    };
    let start = {
        let cli = cli.clone();
        move |config: Config| {
            let cli = cli(config.port);
            boot::run_reloading(config, move || {
                Config::load_with_vars(cli.clone(), &no_vars)
            })
        }
    };
    let (server, base, _) = spawn_server_with(
        &client,
        |port| Config {
            // Test seams, not settings: the in-process restart carries them over.
            discovery_bind_addr: None,
            provider_endpoints: ProviderEndpoints::offline(),
            ..Config::load_with_vars(cli(port), &no_vars).expect("load the configuration")
        },
        start,
    )
    .await;
    let tok = token(&client, &base).await;

    let renamed = unique_name("ferrofin-reloaded");
    write_config(&renamed);
    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    wait_for_new_lifetime(&client, &base, &renamed, &tok).await;

    std::fs::write(&config_file, "server_name = \"unterminated\n").expect("break config.toml");
    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    wait_for_new_lifetime(&client, &base, &renamed, &tok).await;
    assert!(
        !server.is_finished(),
        "a broken config.toml must not stop the server"
    );

    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
}

/// gl-555: a base URL saved on the Networking page marks a restart pending,
/// changes nothing before it, and the next lifetime mounts, redirects to and
/// advertises it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_networking_page_base_url_applies_on_the_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let (server, base, config) = spawn_server(&client, |port| Config {
        server_name: "ferrofin-base-url".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(tmp.path())
    })
    .await;
    let tok = token(&client, &base).await;
    let auth = format!("{CLIENT}, Token=\"{tok}\"");
    let url = format!("{base}/System/Configuration/network");
    let mut network: serde_json::Value = client
        .get(&url)
        .header("Authorization", &auth)
        .send()
        .await
        .expect("network request")
        .json()
        .await
        .expect("network JSON");
    // As jellyfin-web's Networking page saves it: the whole document back.
    network["BaseUrl"] = "/jellyfin".into();
    let saved = client
        .post(&url)
        .header("Authorization", &auth)
        .json(&network)
        .send()
        .await
        .expect("save request")
        .status();
    assert!(saved.is_success(), "{saved}");
    let info = system_info(&client, &base, &tok).await.expect("info");
    assert_eq!(info["HasPendingRestart"], true, "the save marks a restart");

    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    let mounted = format!("{base}/jellyfin");
    wait_for_new_lifetime(&client, &mounted, &config.server_name, &tok).await;
    let outside = client
        .get(format!("{base}/System/Info/Public"))
        .send()
        .await
        .expect("request outside the mount");
    assert_eq!(outside.status(), 302);
    assert_eq!(outside.headers()["location"], "/jellyfin/web/");
    let public: serde_json::Value = client
        .get(format!("{mounted}/System/Info/Public"))
        .send()
        .await
        .expect("public info")
        .json()
        .await
        .expect("public JSON");
    assert_eq!(public["LocalAddress"], mounted.as_str());

    assert_eq!(post(&client, &mounted, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
}

/// gl-554: a Local HTTP port saved on the Networking page marks a restart
/// pending, and the next lifetime listens on and advertises it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_networking_page_port_applies_on_the_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (server, base, config) = spawn_server(&client, |port| Config {
        server_name: "ferrofin-page-port".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(tmp.path())
    })
    .await;
    let tok = token(&client, &base).await;
    let mut network = get_json(&client, &base, "/System/Configuration/network", &tok).await;
    let page_port = std::iter::repeat_with(free_port)
        .find(|&page_port| page_port != config.port)
        .expect("another free port");
    // As jellyfin-web's Networking page saves it: the whole document back.
    network["InternalHttpPort"] = page_port.into();
    let (saved, _) = post_json(
        &client,
        &base,
        "/System/Configuration/network",
        &tok,
        &network,
    )
    .await;
    assert_eq!(saved, 204);
    let info = system_info(&client, &base, &tok).await.expect("info");
    assert_eq!(info["HasPendingRestart"], true, "the save marks a restart");
    // gl-1701: and clears `IsPortAuthorized`, saved on its own task.
    let deadline = std::time::Instant::now() + REQUEST_TIMEOUT;
    while get_json(&client, &base, "/System/Configuration", &tok).await["IsPortAuthorized"] != false
    {
        assert!(
            std::time::Instant::now() < deadline,
            "IsPortAuthorized was never cleared"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    let moved = format!("http://127.0.0.1:{page_port}");
    wait_for_new_lifetime(&client, &moved, &config.server_name, &tok).await;
    let info = system_info(&client, &moved, &tok).await.expect("info");
    assert_eq!(info["LocalAddress"], moved.as_str(), "the advertised URL");
    assert_eq!(
        get_json(&client, &moved, "/System/Configuration", &tok).await["IsPortAuthorized"],
        true,
        "the next lifetime authorizes the port again"
    );
    assert!(
        !is_up(&client, &base, &config.server_name).await,
        "the old port is closed"
    );

    assert_eq!(post(&client, &moved, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
}

/// gl-319: the named configurations a release before 1.6.0 kept in
/// `config/users/named/` are moved to `config/` before the configuration
/// manager reads (or seeds from Jellyfin's XML) anything, a link is left for
/// that release while it still serves, and the next lifetime removes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_configurations_an_earlier_release_left_are_moved_at_boot() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join("config");
    let legacy = config_dir.join("users").join("named");
    std::fs::create_dir_all(&legacy).expect("legacy directory");
    std::fs::write(legacy.join("encoding.json"), r#"{"EncoderPreset":"slow"}"#).expect("encoding");
    std::fs::write(legacy.join("network.json"), r#"{"AutoDiscovery":false}"#).expect("network");
    // Seeded only while `network.json` is missing: a move after the seeding
    // would replace the saved document with this one.
    std::fs::write(
        config_dir.join("network.xml"),
        "<NetworkConfiguration><AutoDiscovery>true</AutoDiscovery></NetworkConfiguration>",
    )
    .expect("network.xml");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (server, base, config) = spawn_server(&client, |port| Config {
        server_name: "ferrofin-named-move".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(tmp.path())
    })
    .await;
    let tok = token(&client, &base).await;
    let saved = async |tok: &str| {
        let network = get_json(&client, &base, "/System/Configuration/network", tok).await;
        let encoding = get_json(&client, &base, "/System/Configuration/encoding", tok).await;
        (
            network["AutoDiscovery"].clone(),
            encoding["EncoderPreset"].clone(),
        )
    };
    assert_eq!(saved(&tok).await, (false.into(), "slow".into()));
    for file in ["encoding.json", "network.json"] {
        assert!(config_dir.join(file).is_file(), "{file} moved");
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(legacy.join(file))
                .expect("link")
                .is_symlink(),
            "{file} linked back"
        );
    }

    assert_eq!(post(&client, &base, "/System/Restart", &tok).await, 204);
    wait_for_new_lifetime(&client, &base, &config.server_name, &tok).await;
    assert!(!legacy.exists(), "the next lifetime removes the links");
    assert_eq!(saved(&tok).await, (false.into(), "slow".into()));

    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
}

/// Saved dashboard settings survive a new lifetime, while the restart flag
/// clears. The old session token must still authorize these checks.
async fn prepare_dashboard_restart(
    client: &reqwest::Client,
    base: &str,
    token: &str,
) -> serde_json::Value {
    let mut config = get_json(client, base, "/System/Configuration", token).await;
    config["UICulture"] = serde_json::json!("de");
    config["QuickConnectAvailable"] = serde_json::json!(false);
    config["ParallelImageEncodingLimit"] = serde_json::json!(2);
    assert_eq!(
        post_json(client, base, "/System/Configuration", token, &config)
            .await
            .0,
        204
    );
    let info = get_json(client, base, "/System/Info", token).await;
    assert_eq!(info["HasPendingRestart"], true);
    config
}

async fn assert_dashboard_restarted(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    expected: &serde_json::Value,
) {
    let actual = get_json(client, base, "/System/Configuration", token).await;
    assert_eq!(
        &actual, expected,
        "saved settings survive the new host lifetime"
    );
    assert_eq!(
        get_json(client, base, "/System/Info", token).await["HasPendingRestart"],
        false
    );
    assert_eq!(
        get_json(client, base, "/QuickConnect/Enabled", token).await,
        false
    );
}

async fn discover(address: std::net::SocketAddr) -> serde_json::Value {
    let client = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("UDP client");
    client
        .send_to(b"who is JellyfinServer?", address)
        .await
        .expect("discovery request");
    let mut buffer = [0; 4096];
    let (length, source) =
        tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
            .await
            .expect("discovery deadline")
            .expect("discovery response");
    assert_eq!(source, address);
    serde_json::from_slice(&buffer[..length]).expect("discovery JSON")
}

async fn get_json(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    token: &str,
) -> serde_json::Value {
    client
        .get(format!("{base}{path}"))
        .header("Authorization", format!("{CLIENT}, Token=\"{token}\""))
        .send()
        .await
        .expect("request")
        .json()
        .await
        .expect("json")
}

async fn post_json(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    token: &str,
    body: &serde_json::Value,
) -> (u16, serde_json::Value) {
    let resp = client
        .post(format!("{base}{path}"))
        .header("Authorization", format!("{CLIENT}, Token=\"{token}\""))
        .json(body)
        .send()
        .await
        .expect("request");
    let status = resp.status().as_u16();
    let body = resp.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// `POST /Backup/Restore` schedules the archive and restarts; the restarted host
/// boots from the restored tree (Jellyfin's `ScheduleRestoreAndRestartServer` +
/// `RestoreBackupPath` sequence).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backup_restore_applies_on_the_in_process_restart() {
    let _serial = BACKUP_SERIAL.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (server, base, config) = spawn_server(&client, |port| Config {
        server_name: "ferrofin-restore".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(tmp.path())
    })
    .await;
    let name = config.server_name;
    let tok = token(&client, &base).await;

    // A distinctive config value, backed up, then overwritten.
    let branding = |text: &str| serde_json::json!({"LoginDisclaimer": text, "CustomCss": "", "SplashscreenEnabled": false});
    let (st, _) = post_json(
        &client,
        &base,
        "/System/Configuration/Branding",
        &tok,
        &branding("before"),
    )
    .await;
    assert_eq!(st, 204);
    let (st, manifest) = post_json(
        &client,
        &base,
        "/Backup/Create",
        &tok,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(st, 200, "{manifest}");
    // The release that wrote it, not the crate's placeholder version (gl-235).
    assert_eq!(manifest["ServerVersion"], ferrofin_health::RELEASE_VERSION);
    let archive = manifest["Path"].as_str().expect("archive path").to_owned();
    // A DATABASE change after the backup: a user that must be gone after restore.
    let (st, created) = post_json(
        &client,
        &base,
        "/Users/New",
        &tok,
        &serde_json::json!({"Name": "post-backup", "Password": "pw"}),
    )
    .await;
    assert_eq!(st, 200, "{created}");
    let post_backup_user = created["Id"].as_str().expect("user id").to_owned();
    let (st, _) = post_json(
        &client,
        &base,
        "/System/Configuration/Branding",
        &tok,
        &branding("after"),
    )
    .await;
    assert_eq!(st, 204);
    assert_eq!(
        get_json(&client, &base, "/Branding/Configuration", &tok).await["LoginDisclaimer"],
        "after"
    );

    // Restore: 204, the server restarts, and the backed-up value is live again.
    let (st, _) = post_json(
        &client,
        &base,
        "/Backup/Restore",
        &tok,
        &serde_json::json!({"ArchiveFileName": archive}),
    )
    .await;
    assert_eq!(st, 204);
    // `tok` predates the backup, so the restored database still knows it.
    wait_for_new_lifetime(&client, &base, &name, &tok).await;
    assert!(!server.is_finished(), "restore restarts in-process");
    let tok = token(&client, &base).await;
    assert_eq!(
        get_json(&client, &base, "/Branding/Configuration", &tok).await["LoginDisclaimer"],
        "before"
    );
    let users = get_json(&client, &base, "/Users", &tok).await;
    assert!(
        !users
            .as_array()
            .expect("users")
            .iter()
            .any(|u| u["Id"] == post_backup_user),
        "the restored database predates the user: {users}"
    );

    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
}

/// The server's binary on the SQLite database of `data_dir`, once it answers, and
/// where; what it logs goes to `log`.
#[cfg(unix)]
async fn start_binary(
    client: &reqwest::Client,
    data_dir: &std::path::Path,
    log: &std::path::Path,
) -> (binary::Child, String) {
    let (port, name) = (free_port(), unique_name("ferrofin-killed-restore"));
    let output = std::fs::File::create(log).expect("log");
    let mut server = binary::Child(
        binary::ferrofin(data_dir)
            .args(["--bind", "127.0.0.1", "--port", &port.to_string()])
            .env("FERROFIN_SERVER_NAME", &name)
            .env("FERROFIN_ADMIN_USER", ADMIN_USER)
            .env("FERROFIN_ADMIN_PASSWORD", ADMIN_PASSWORD)
            // It would decide what is logged.
            .env_remove("RUST_LOG")
            .stderr(output.try_clone().expect("log"))
            .stdout(output)
            .spawn()
            .expect("start ferrofin-server"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let deadline = std::time::Instant::now() + STARTUP_DEADLINE;
    while !is_up(client, &base, &name).await {
        assert!(std::time::Instant::now() < deadline, "it never answered");
        assert!(
            server.0.try_wait().expect("status").is_none(),
            "it did not start: {}",
            std::fs::read_to_string(log).expect("log")
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (server, base)
}

/// A restore that is killed while it extracts the archive has replaced nothing. The
/// next start serves what was there, and its log says what became of the restore.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restore_killed_while_it_extracts_does_not_stop_the_next_start() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (data_dir, log) = (tmp.path().join("data"), tmp.path().join("log"));
    // The archive's last two files.
    let [before, last] = ["collections/before", "playlists/last"].map(|file| {
        let file = data_dir.join("data").join(file);
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(&file, "").expect("write");
        file
    });
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (server, base) = start_binary(&client, &data_dir, &log).await;
    let tok = token(&client, &base).await;
    let (st, manifest) = post_json(
        &client,
        &base,
        "/Backup/Create",
        &tok,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(st, 200, "{manifest}");
    let branding = serde_json::json!({"LoginDisclaimer": "after", "SplashscreenEnabled": false});
    let user = serde_json::json!({"Name": "after", "Password": "pw"});
    let changes = [
        ("/System/Configuration/Branding", &branding),
        ("/Users/New", &user),
    ];
    for (path, change) in changes {
        let (st, answer) = post_json(&client, &base, path, &tok, change).await;
        assert!(st < 300, "{path}: {st} {answer}");
    }

    // The restore stops at its last file: nobody reads this pipe.
    let pipe = format!("{}.restore-tmp", last.display());
    let name = std::ffi::CString::new(pipe).expect("a path");
    // SAFETY: a valid path, which `name` outlives.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let archive = serde_json::json!({"ArchiveFileName": manifest["Path"]});
    let (st, _) = post_json(&client, &base, "/Backup/Restore", &tok, &archive).await;
    assert_eq!(st, 204);
    let extracted = before.with_file_name("before.restore-tmp");
    let deadline = std::time::Instant::now() + STARTUP_DEADLINE;
    while !extracted.exists() {
        assert!(std::time::Instant::now() < deadline, "never extracted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(server);
    let warning = "a restore was stopped before it was done";
    let first_log = std::fs::read_to_string(&log).expect("log");
    assert!(!first_log.contains(warning), "{first_log}");

    let (server, base) = start_binary(&client, &data_dir, &log).await;
    let tok = token(&client, &base).await;
    let users = get_json(&client, &base, "/Users", &tok).await;
    let users = users.as_array().expect("users");
    assert!(
        users.iter().any(|user| user["Name"] == "after"),
        "{users:?}"
    );
    let branding = get_json(&client, &base, "/Branding/Configuration", &tok).await;
    assert_eq!(branding["LoginDisclaimer"], "after");
    drop(server);
    let log = std::fs::read_to_string(&log).expect("log");
    let warned = log.lines().find(|line| line.contains(warning)).expect(&log);
    assert!(warned.contains("ferrofin.db.restore-tmp"), "{warned}");
}

/// A restore killed under an earlier version left an unfinished copy of the
/// directories' own markers, and no later start got past it. One killed today still
/// leaves those of a cache kept inside the configuration directory.
#[cfg(unix)]
#[rstest::rstest]
#[case::by_an_earlier_version(["config/.jellyfin-config", "root/.jellyfin-root"])]
#[case::in_a_cache_inside_the_configuration([
    "config/cache/.jellyfin-cache",
    "config/cache/transcodes/.jellyfin-transcode",
])]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_marker_does_not_stop_the_start(#[case] markers: [&str; 2]) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (data_dir, log) = (tmp.path().join("data"), tmp.path().join("log"));
    for marker in markers {
        let left = data_dir.join(format!("{marker}.restore-tmp"));
        std::fs::create_dir_all(left.parent().expect("a folder")).expect("mkdir");
        std::fs::write(left, "").expect("write");
    }
    let cache = data_dir.join("config/cache");
    let cache = cache.to_str().expect("a path");
    let config = format!("cache_dir = {cache:?}\n");
    std::fs::write(data_dir.join("config.toml"), config).expect("config.toml");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");

    let (_server, base) = start_binary(&client, &data_dir, &log).await;

    let tok = token(&client, &base).await;
    // `cache_dir` was not ignored: the second case's leftovers are in the cache it names.
    let info = get_json(&client, &base, "/System/Info", &tok).await;
    assert_eq!(info["TranscodingTempPath"], format!("{cache}/transcodes"));
}

/// `Program.StartApp` checks the server's directories first (Ferrofin, once
/// logging has started): a layout that points two of them at one directory stops the
/// boot before a scheduled restore is applied or a database is opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clashing_layout_stops_the_boot_before_the_restore_and_the_database() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        port: free_port(),
        ..Config::test_stub(tmp.path())
    };
    config.cache_dir = config.data_dir.clone();
    // `POST /Backup/Restore`'s marker, naming an archive the boot never reaches.
    let pending = config.data_dir.join("data/backups/restore-pending");
    std::fs::create_dir_all(pending.parent().expect("backups dir")).expect("mkdir");
    std::fs::write(&pending, "never-applied.zip").expect("schedule a restore");
    let database = config.database_path();

    let refused = tokio::time::timeout(
        REFUSAL_DEADLINE,
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Runtime::new()
                .expect("server runtime")
                .block_on(ferrofin_server::run(config))
        }),
    )
    .await
    .expect("a clashing layout must stop the boot, not serve")
    .expect("server thread did not panic")
    .expect_err("a clashing layout must not start");

    let message = format!("{refused:#}");
    assert!(
        message.contains("Expected to find only .jellyfin-cache but found marker for"),
        "{message}"
    );
    assert!(!database.exists(), "the refused start opened a database");
    assert!(pending.is_file(), "the refused start applied the restore");
}

/// Jellyfin 12.2's start-over guard: a server that has been set up refuses to
/// start once its database is gone — instead of creating an empty one and
/// seeding a new administrator — and creates nothing; a scheduled restore that
/// brings the database back starts it again, users and passwords intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_set_up_server_refuses_a_missing_database_until_a_restore_brings_it_back() {
    let _serial = BACKUP_SERIAL.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let make_config = |port| Config {
        server_name: "ferrofin-start-over".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(tmp.path())
    };
    // Seeding the configured administrator marks setup as completed.
    let (server, base, _) = spawn_server(&client, make_config).await;
    let tok = token(&client, &base).await;
    let admin_id = get_json(&client, &base, "/Users/Me", &tok).await["Id"].clone();
    assert!(admin_id.is_string(), "{admin_id}");
    let (st, manifest) = post_json(
        &client,
        &base,
        "/Backup/Create",
        &tok,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(st, 200, "{manifest}");
    let archive = std::path::PathBuf::from(manifest["Path"].as_str().expect("archive path"));
    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");

    let database = make_config(0).database_path();
    for suffix in ["", "-wal", "-shm"] {
        let mut path = database.clone().into_os_string();
        path.push(suffix);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("remove {}: {e}", path.to_string_lossy()),
        }
    }

    let config = make_config(free_port());
    let refused = tokio::time::timeout(
        REFUSAL_DEADLINE,
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Runtime::new()
                .expect("server runtime")
                .block_on(ferrofin_server::run(config))
        }),
    )
    .await
    .expect("a set-up server without its database must refuse to start, not serve")
    .expect("server thread did not panic")
    .expect_err("a set-up server must not start without its database");
    let message = format!("{refused:#}");
    assert!(message.contains("the database does not exist"), "{message}");
    assert!(message.contains("IsStartupWizardCompleted"), "{message}");
    assert!(!database.exists(), "the refused start created a database");

    // `POST /Backup/Restore`'s marker, as the endpoint writes it.
    std::fs::write(
        archive.with_file_name("restore-pending"),
        archive
            .file_name()
            .expect("archive name")
            .as_encoded_bytes(),
    )
    .expect("schedule the restore");
    let (server, base, _) = spawn_server(&client, make_config).await;
    let tok = token(&client, &base).await;
    assert_eq!(
        get_json(&client, &base, "/Users/Me", &tok).await["Id"],
        admin_id,
        "the restored database's administrator, not a newly seeded one"
    );
    assert_eq!(post(&client, &base, "/System/Shutdown", &tok).await, 204);
    tokio::task::spawn_blocking(move || server.join())
        .await
        .expect("join task")
        .expect("server thread did not panic")
        .expect("run exits cleanly");
}

/// The shared boot helper (`support/boot.rs`) every real-server test uses: two
/// servers configured alike, the second handed the port the first holds, and
/// it comes up on another port rather than taking the first for its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_loses_its_port_retries_instead_of_attaching_to_the_holder() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client");
    let (first, first_base, first_config) = spawn_server(&client, |port| Config {
        port,
        ..Config::test_stub(&tmp.path().join("first"))
    })
    .await;
    let handed_the_taken_port = std::sync::atomic::AtomicBool::new(false);
    let (second, second_base, _) = spawn_server(&client, |port| Config {
        port: if handed_the_taken_port.swap(true, std::sync::atomic::Ordering::Relaxed) {
            port
        } else {
            first_config.port
        },
        ..Config::test_stub(&tmp.path().join("second"))
    })
    .await;
    assert_ne!(
        second_base, first_base,
        "attached to the server holding the port"
    );

    for (base, server) in [(first_base, first), (second_base, second)] {
        let login: serde_json::Value = client
            .post(format!("{base}/Users/AuthenticateByName"))
            .header("Authorization", CLIENT)
            .json(&serde_json::json!({"Username": "admin", "Pw": ""}))
            .send()
            .await
            .expect("auth request")
            .json()
            .await
            .expect("auth json");
        let tok = login["AccessToken"].as_str().expect("access token");
        assert_eq!(post(&client, &base, "/System/Shutdown", tok).await, 204);
        tokio::task::spawn_blocking(move || server.join())
            .await
            .expect("join task")
            .expect("server thread did not panic")
            .expect("run exits cleanly");
    }
}
