//! Every scheduled task the server lists, hidden ones included, started as the
//! dashboard starts it, over a library with a film.
//!
//! Many find nothing to do here. What each one reads and writes is checked by
//! the tests beside its code.

#[path = "support/boot.rs"]
mod boot;
#[path = "support/trickplay.rs"]
mod fixture;

use fixture::Fixture;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_task_over_a_library_ends_completed() {
    let mut fixture = Fixture::start().await;
    // This test runs the tasks itself.
    boot::drop_wall_clock_triggers(&fixture.client, &fixture.base, &fixture.auth).await;
    fixture.options["EnableTrickplayImageExtraction"] = json!(true);
    fixture.save_options().await;
    let tasks = fixture.get("/ScheduledTasks").await;
    let tasks = tasks.as_array().unwrap().iter();
    let keys: Vec<_> = tasks.map(|task| task["Key"].as_str().unwrap()).collect();
    for expected in [
        "AudioNormalization",
        "CPBIntroSkipperCleanCache",
        "CleanActivityLog",
        "CleanLogFiles",
        "CleanupUserDataTask",
        "DeleteCacheFiles",
        "DeleteTranscodeFiles",
        "DownloadLyrics",
        "DownloadSubtitles",
        "IntroSkipperDetectSegmentsTask",
        "KeyframeExtraction",
        "LdapProfileImageSync",
        "MergeEpisodesTask",
        "MergeMoviesTask",
        "MoveTrickplayImages",
        "OptimizeDatabaseTask",
        "PluginUpdates",
        "RefreshChapterImages",
        "RefreshGuide",
        "RefreshInternetChannels",
        "RefreshLibrary",
        "RefreshPeople",
        "RefreshTrickplayImages",
        "TaskExtractMediaSegments",
        "TmdbRefreshUpcomingEpisodes",
    ] {
        assert!(keys.contains(&expected), "no {expected} in {keys:?}");
    }
    for key in keys {
        fixture.run_task(key).await; // asserts the result
    }
    // One task's work, which no later task removed.
    fixture.wait_tile(2).await;
    fixture.finish().await;
}
