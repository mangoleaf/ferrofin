//! What the live-stream holder map keeps (gl-1490): sessions of streams the
//! server has open, and nothing else a client names. A divergence from v12.4,
//! whose `_activeLiveStreamSessions` keeps any `LiveStreamId` a playback report
//! names until a release names it again.

use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use ferrofin_model::session::{PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo};
use ferrofin_traits::library::MediaSourceManager as _;
use ferrofin_traits::session::SessionManager as _;
use uuid::Uuid;

use super::{
    FerrofinSessionManager, RecordingMediaSources, manager_recording_releases, seed_named_user,
    test_db,
};

/// A manager over `sources` with one session per device.
async fn viewers<const N: usize>(
    sources: &Arc<RecordingMediaSources>,
    devices: [&str; N],
) -> (Arc<FerrofinSessionManager>, [String; N]) {
    let db = test_db().await;
    let mgr = manager_recording_releases(&db, sources);
    let user = seed_named_user(&db, Uuid::new_v4(), "viewer").await;
    let mut sessions = devices.map(str::to_owned);
    for session in &mut sessions {
        let opened = mgr
            .log_session_activity("Web", "1.0", session, "TV", "e", Some(&user))
            .await
            .expect("session");
        *session = opened.id.expect("session id");
    }
    (mgr, sessions)
}

async fn start(mgr: &FerrofinSessionManager, session: &str, stream: &str) {
    mgr.on_playback_start(&PlaybackStartInfo {
        session_id: Some(session.to_owned()),
        live_stream_id: Some(stream.to_owned()),
        play_session_id: Some(format!("play-{session}")),
        ..PlaybackStartInfo::default()
    })
    .await
    .expect("start");
}

async fn progress(mgr: &FerrofinSessionManager, session: &str, stream: &str) {
    let report = PlaybackProgressInfo {
        session_id: Some(session.to_owned()),
        live_stream_id: Some(stream.to_owned()),
        play_session_id: Some(format!("play-{session}")),
        ..PlaybackProgressInfo::default()
    };
    mgr.on_playback_progress(&report, false)
        .await
        .expect("progress");
}

async fn stop(mgr: &FerrofinSessionManager, session: &str, stream: &str) {
    mgr.on_playback_stopped(&PlaybackStopInfo {
        session_id: Some(session.to_owned()),
        live_stream_id: Some(stream.to_owned()),
        ..PlaybackStopInfo::default()
    })
    .await
    .expect("stop");
}

/// The streams the map has holders for, sorted.
async fn held(mgr: &FerrofinSessionManager) -> Vec<String> {
    let holders = mgr.active_live_stream_sessions.lock().await;
    let mut ids: Vec<String> = holders.keys().cloned().collect();
    ids.sort();
    ids
}

fn closes(sources: &RecordingMediaSources) -> usize {
    sources.closed.lock().expect("closed mutex").len()
}

#[tokio::test]
async fn a_report_naming_a_stream_that_is_not_open_registers_no_holder() {
    let sources = RecordingMediaSources::opened(&["open"]);
    let (mgr, [viewer]) = viewers(&sources, ["tv"]).await;
    for n in 0..3 {
        start(&mgr, &viewer, &format!("made-up-start-{n}")).await;
        progress(&mgr, &viewer, &format!("made-up-progress-{n}")).await;
    }
    assert_eq!(held(&mgr).await, Vec::<String>::new());

    progress(&mgr, &viewer, "open").await;
    assert_eq!(held(&mgr).await, ["open"]);
}

/// The open streams are found ignoring case (`_openStreams` is an
/// `OrdinalIgnoreCase` dictionary), and so is `_activeLiveStreamSessions`.
#[tokio::test]
async fn every_spelling_of_an_open_stream_is_one_entry() {
    let sources = RecordingMediaSources::opened(&["Live-A1", "Live-A1"]);
    let (mgr, [one, two]) = viewers(&sources, ["tv", "phone"]).await;
    for spelling in ["Live-A1", "live-a1", "LIVE-A1"] {
        progress(&mgr, &one, spelling).await;
    }
    start(&mgr, &two, "LIVE-a1").await;
    assert_eq!(held(&mgr).await, ["live-a1"]);

    stop(&mgr, &one, "LIVE-A1").await;
    stop(&mgr, &one, "live-a1").await;
    assert_eq!(closes(&sources), 1, "one viewer releases once");
    assert_eq!(held(&mgr).await, ["live-a1"], "the other still watches");
}

/// `POST /LiveStreams/Close` lowers the consumer count without a holder, so a
/// release can close a stream that still has one.
#[tokio::test]
async fn the_release_that_closes_a_stream_drops_its_other_holders() {
    let sources = RecordingMediaSources::opened(&["shared", "shared", "other"]);
    let (mgr, [one, two, three]) = viewers(&sources, ["tv", "phone", "tablet"]).await;
    start(&mgr, &one, "shared").await;
    start(&mgr, &two, "shared").await;
    start(&mgr, &three, "other").await;
    sources.close_live_stream("shared").await.expect("close");

    stop(&mgr, &one, "shared").await;
    assert_eq!(held(&mgr).await, ["other"]);
}

#[tokio::test]
async fn the_minute_check_drops_the_holders_of_a_stream_closed_elsewhere() {
    let sources = RecordingMediaSources::opened(&["closed", "watched"]);
    let (mgr, [one, two]) = viewers(&sources, ["tv", "phone"]).await;
    start(&mgr, &one, "closed").await;
    start(&mgr, &two, "watched").await;
    sources.close_live_stream("closed").await.expect("close");
    assert_eq!(held(&mgr).await, ["closed", "watched"]);

    mgr.run_playback_checks_at(1, 0, TimeDelta::hours(24), Utc::now())
        .await;
    assert_eq!(held(&mgr).await, ["watched"]);
}
