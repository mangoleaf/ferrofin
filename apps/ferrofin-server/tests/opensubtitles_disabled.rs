//! Disabling the OpenSubtitles plugin takes its subtitle provider out of the
//! library options' subtitle fetchers at once, and enabling it brings it back
//! (gl-2025): upstream's `PluginManager.LoadAssemblies` never loads a disabled
//! plugin's `ISubtitleProvider`. Its settings page goes and comes back with it
//! (gl-2110): a disabled plugin's `IHasWebPages` yields nothing.

use std::time::Duration;

use ferrofin_server::config::Config;
use serde_json::{Value, json};

#[path = "support/boot.rs"]
mod boot;

const CLIENT: &str = r#"MediaBrowser Client="opensubtitles-test", Device="fixture", DeviceId="opensubtitles-disabled", Version="1""#;

/// The OpenSubtitles plugin's id, as `GET /Plugins` lists it.
const PLUGIN: &str = "4b9ed42f518548b598036ff2989014c4";

async fn send(request: reqwest::RequestBuilder) -> reqwest::Response {
    let response = request.send().await.unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    response
}

async fn subtitle_fetchers(client: &reqwest::Client, base: &str, auth: &str) -> Vec<String> {
    let options: Value = send(
        client
            .get(format!(
                "{base}/Libraries/AvailableOptions?libraryContentType=movies"
            ))
            .header("Authorization", auth),
    )
    .await
    .json()
    .await
    .unwrap();
    options["SubtitleFetchers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fetcher| fetcher["Name"].as_str().unwrap().to_owned())
        .collect()
}

/// The names of the plugin's pages `GET /web/ConfigurationPages` lists, each
/// labelled with the plugin's name, as jellyfin-web's Settings link shows it.
async fn settings_pages(client: &reqwest::Client, base: &str, auth: &str) -> Vec<String> {
    let pages: Value = send(
        client
            .get(format!("{base}/web/ConfigurationPages"))
            .header("Authorization", auth),
    )
    .await
    .json()
    .await
    .unwrap();
    pages
        .as_array()
        .unwrap()
        .iter()
        .filter(|page| {
            page["PluginId"].as_str().map(|id| id.replace('-', "")) == Some(PLUGIN.to_owned())
        })
        .map(|page| {
            assert_eq!(page["DisplayName"], "Open Subtitles", "{page}");
            page["Name"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// The status, content type and body of a dashboard page fetched as
/// jellyfin-web fetches it: by name, without a token.
async fn settings_page(client: &reqwest::Client, base: &str, name: &str) -> (u16, String, Vec<u8>) {
    let response = client
        .get(format!("{base}/web/configurationpage?name={name}"))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .map_or_else(String::new, |value| value.to_str().unwrap().to_owned());
    (
        status,
        content_type,
        response.bytes().await.unwrap().to_vec(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_opensubtitles_is_no_subtitle_fetcher_and_has_no_settings_page() {
    let tmp = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();
    let (server, base, _) = boot::spawn_server(&client, |port| Config {
        port,
        ..Config::test_stub(tmp.path())
    })
    .await;
    let login: Value = send(
        client
            .post(format!("{base}/Users/AuthenticateByName"))
            .header("Authorization", CLIENT)
            .json(&json!({"Username": "admin", "Pw": ""})),
    )
    .await
    .json()
    .await
    .unwrap();
    let token = login["AccessToken"].as_str().unwrap();
    let auth = format!("{CLIENT}, Token=\"{token}\"");
    let toggle = |action: &str| {
        client
            .post(format!("{base}/Plugins/{PLUGIN}/25.0.0.0/{action}"))
            .header("Authorization", &auth)
    };

    assert_eq!(
        subtitle_fetchers(&client, &base, &auth).await,
        ["Open Subtitles"]
    );
    // The plugin's own page and script, served as upstream serves them.
    let [page, script] = ferrofin_providers::opensubtitles::config_pages();
    assert_eq!(
        settings_pages(&client, &base, &auth).await,
        ["opensubtitles", "opensubtitlesjs"]
    );
    assert_eq!(
        settings_page(&client, &base, "opensubtitles").await,
        (200, "text/html; charset=utf-8".to_owned(), page.bytes)
    );
    assert_eq!(
        settings_page(&client, &base, "opensubtitlesjs").await,
        (200, "application/javascript".to_owned(), script.bytes)
    );
    send(toggle("Disable")).await;
    assert_eq!(
        subtitle_fetchers(&client, &base, &auth).await,
        Vec::<String>::new()
    );
    assert_eq!(
        settings_pages(&client, &base, &auth).await,
        Vec::<String>::new()
    );
    assert_eq!(settings_page(&client, &base, "opensubtitles").await.0, 404);
    send(toggle("Enable")).await;
    assert_eq!(
        subtitle_fetchers(&client, &base, &auth).await,
        ["Open Subtitles"]
    );
    assert_eq!(
        settings_pages(&client, &base, &auth).await,
        ["opensubtitles", "opensubtitlesjs"]
    );

    send(
        client
            .post(format!("{base}/System/Shutdown"))
            .header("Authorization", &auth),
    )
    .await;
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
