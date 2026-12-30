//! A playing session's position advances by a second each second between its
//! client's reports (C# `SessionInfo.StartAutomaticProgress`), while the
//! position the client last reported stays apart for the idle stop. The four
//! `SessionInfoTests` cases (v12.4) are here, with what the automated
//! `OnPlaybackProgress` announces and leaves alone.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use ferrofin_db::Database;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::session::{
    PlayMethod, PlaybackProgressInfo, PlaybackStopInfo, TranscodingInfo,
};
use ferrofin_traits::library::{LibraryManager as _, UserDataManager as _};
use ferrofin_traits::session::{SessionEvent, SessionManager as _};
use rstest::rstest;
use tokio::time::Instant;
use uuid::Uuid;

use super::super::{FerrofinSessionManager, SessionInfo};
use super::{
    FerrofinEventManager, FerrofinUserDataManager, FixedConfig, checked_in_at,
    default_server_configuration, library_manager, manager_with_events, playing_session, raised,
    record_event, test_db,
};

/// `ProgressIncrement`: one second.
const SECOND: i64 = 10_000_000;

/// One session whose client reported the start of a movie.
struct Fixture {
    mgr: Arc<FerrofinSessionManager>,
    events: Arc<FerrofinEventManager>,
    db: Database,
    session_id: String,
    item_id: Uuid,
    user_id: Uuid,
}

impl Fixture {
    async fn playing(position_ticks: Option<i64>, paused: bool) -> Self {
        let db = test_db().await;
        let (mgr, events) = manager_with_events(&db);
        let (session_id, item_id, user_id) =
            playing_session(&db, &mgr, "dev-auto", position_ticks, paused).await;
        Self {
            mgr,
            events,
            db,
            session_id,
            item_id,
            user_id,
        }
    }

    fn report(&self, position_ticks: Option<i64>) -> PlaybackProgressInfo {
        PlaybackProgressInfo {
            session_id: Some(self.session_id.clone()),
            item_id: self.item_id,
            play_session_id: Some("play-1".to_owned()),
            position_ticks,
            ..PlaybackProgressInfo::default()
        }
    }

    async fn session(&self) -> SessionInfo {
        self.mgr
            .get_session_snapshot(&self.session_id)
            .await
            .expect("session")
    }

    /// The position shown, and the one the client last reported.
    async fn positions(&self) -> (Option<i64>, Option<i64>) {
        let session = self.session().await;
        (
            session.play_state.position_ticks,
            session.last_playback_check_in_position_ticks,
        )
    }

    /// Gives the library row a runtime.
    async fn store_runtime(&self, ticks: i64) {
        let library = library_manager(&self.db);
        let mut row = library
            .get_item_by_id(self.item_id)
            .await
            .unwrap()
            .expect("row");
        row.run_time_ticks = Some(ticks);
        library.update_items(&[row], None).await.unwrap();
    }

    /// The position saved in the user's data.
    async fn saved_position(&self) -> Option<i64> {
        let config = FixedConfig {
            config: default_server_configuration(),
        };
        FerrofinUserDataManager::new(self.db.clone(), Arc::new(config))
            .get_user_data_dto(self.item_id, self.user_id)
            .await
            .unwrap()
            .map(|data| data.playback_position_ticks)
    }

    /// One pass of the loop, a second from now: whatever was reported before
    /// is due.
    async fn a_second_later(&self) {
        self.mgr
            .advance_positions(Instant::now() + Duration::from_secs(1))
            .await;
    }
}

/// `AutomaticProgress_AdvancesEstimatedPositionWithoutAdvancingSnapshot`,
/// through the loop itself: asleep while the session is paused, woken by the
/// report that it plays, a second further each second, and still once the
/// client stops.
#[tokio::test]
async fn the_loop_advances_the_position_each_second_until_the_stop() {
    let f = Fixture::playing(Some(100 * SECOND), true).await;
    let sqlite = ferrofin_db::test_support::is_sqlite(&f.db);
    if sqlite {
        // On SQLite the loop does no database I/O, so paused time drives it
        // deterministically: the clock jumps whenever every task waits.
        tokio::time::pause();
    }
    let running = tokio::spawn(Arc::clone(&f.mgr).run_automatic_progress());
    let report = PlaybackProgressInfo {
        item_id: Uuid::nil(),
        item: Some(BaseItemDto::default()),
        ..f.report(Some(200 * SECOND))
    };
    if sqlite {
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(f.positions().await.0, Some(100 * SECOND), "paused");

        f.mgr.on_playback_progress(&report, false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(f.positions().await.0, Some(200 * SECOND));
        tokio::time::sleep(Duration::from_millis(2_300)).await;
        assert_eq!(
            f.positions().await,
            (Some(203 * SECOND), Some(200 * SECOND)),
            "the estimate moved, the reported position did not"
        );
    } else {
        // On PostgreSQL the loop writes its estimate to the session row, so
        // paused time would jump over its database awaits. Drive it in real
        // time and poll for each state with a bounded timeout.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(f.positions().await.0, Some(100 * SECOND), "paused");

        f.mgr.on_playback_progress(&report, false).await.unwrap();
        let advanced = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let (estimate, reported) = f.positions().await;
                if estimate.is_some_and(|ticks| ticks >= 202 * SECOND) {
                    return (estimate, reported);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the estimate advances past the reported position");
        assert_eq!(
            advanced.1,
            Some(200 * SECOND),
            "the reported position did not move"
        );
    }

    let stop = PlaybackStopInfo {
        session_id: Some(f.session_id.clone()),
        ..PlaybackStopInfo::default()
    };
    f.mgr.on_playback_stopped(&stop).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if f.positions().await.0.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the estimate stops after the stop report");
    running.abort();
}

/// `StartAutomaticProgress_SnapshotsClientReportedPosition` and
/// `StartAutomaticProgress_ReplacesSnapshotOnLaterClientReport`: each report
/// replaces both positions, and starts the second over.
#[tokio::test]
async fn a_report_replaces_the_estimate_and_the_reported_position() {
    let f = Fixture::playing(Some(123_456_789), false).await;
    let a_second_after_the_start = Instant::now() + Duration::from_secs(1);
    assert_eq!(f.positions().await, (Some(123_456_789), Some(123_456_789)));

    f.mgr
        .on_playback_progress(&f.report(Some(987_654_321)), false)
        .await
        .unwrap();
    f.mgr.advance_positions(a_second_after_the_start).await;
    assert_eq!(
        f.positions().await,
        (Some(987_654_321), Some(987_654_321)),
        "a second after the start is not yet one after the report"
    );

    let a_second_later = Instant::now() + Duration::from_secs(1);
    f.mgr.advance_positions(a_second_later).await;
    f.mgr.advance_positions(a_second_later).await;
    assert_eq!(
        f.positions().await,
        (Some(987_654_321 + SECOND), Some(987_654_321)),
        "one second passed, however often the loop looks"
    );
}

/// A session that plays no item (the library lost it, and the report carried
/// none) stays put, whoever reported it: nothing would ever end its progress.
#[rstest]
#[case::reported(false)]
#[case::automated(true)]
#[tokio::test]
async fn a_session_that_plays_no_item_does_not_advance(#[case] is_automated: bool) {
    let f = Fixture::playing(Some(100 * SECOND), false).await;
    let progressed = record_event(&f.events, "PlaybackProgress");
    let unknown = PlaybackProgressInfo {
        item_id: Uuid::nil(),
        ..f.report(Some(200 * SECOND))
    };
    f.mgr
        .on_playback_progress(&unknown, is_automated)
        .await
        .unwrap();
    f.a_second_later().await;
    assert_eq!(f.positions().await.0, Some(200 * SECOND));
    assert!(f.session().await.automatic_progress.is_none());
    assert_eq!(progressed.lock().unwrap().len(), 1, "the report's own");
}

/// Sessions due together each announce their progress, and raise the session
/// event, which names none of them, once.
#[tokio::test]
async fn sessions_due_together_raise_one_session_event() {
    let f = Fixture::playing(Some(0), false).await;
    playing_session(&f.db, &f.mgr, "dev-second", Some(0), false).await;
    let progressed = record_event(&f.events, "PlaybackProgress");
    let mut heard = f.mgr.subscribe_session_events().expect("events");
    f.a_second_later().await;
    assert_eq!(progressed.lock().unwrap().len(), 2);
    assert_eq!(
        raised(&mut heard),
        [SessionEvent::PlaybackProgress { is_automated: true }]
    );
}

/// `StartAutomaticProgress_PreservesExactPausedPosition`, and the position
/// moves again once the client reports it plays.
#[tokio::test]
async fn a_paused_session_keeps_its_exact_position() {
    let f = Fixture::playing(Some(456_789_123), true).await;
    f.a_second_later().await;
    assert_eq!(f.positions().await, (Some(456_789_123), Some(456_789_123)));

    f.mgr
        .on_playback_progress(&f.report(Some(456_789_123)), false)
        .await
        .unwrap();
    f.a_second_later().await;
    assert_eq!(f.positions().await.0, Some(456_789_123 + SECOND));
}

/// `OnProgressTimerCallback`'s arithmetic: no position and a negative one
/// count as 0, and the position never reaches the shown item's runtime.
#[rstest]
#[case::no_position(None, Some(60 * SECOND), Some(SECOND))]
#[case::negative(Some(-5 * SECOND), Some(60 * SECOND), Some(SECOND))]
#[case::no_runtime(Some(5 * SECOND), None, Some(6 * SECOND))]
#[case::before_the_end(Some(58 * SECOND), Some(60 * SECOND), Some(59 * SECOND))]
#[case::at_the_end(Some(59 * SECOND), Some(60 * SECOND), Some(59 * SECOND))]
#[tokio::test]
async fn the_position_starts_at_zero_and_stays_below_the_runtime(
    #[case] reported: Option<i64>,
    #[case] runtime: Option<i64>,
    #[case] expected: Option<i64>,
) {
    let f = Fixture::playing(None, false).await;
    let report = PlaybackProgressInfo {
        item: Some(BaseItemDto {
            id: f.item_id,
            run_time_ticks: runtime,
            ..BaseItemDto::default()
        }),
        ..f.report(reported)
    };
    f.mgr.on_playback_progress(&report, false).await.unwrap();
    f.a_second_later().await;
    assert_eq!(f.positions().await, (expected, reported));
}

/// An item no listing has built yet is bounded by its library row's runtime.
#[tokio::test]
async fn an_unbuilt_items_runtime_is_its_library_rows() {
    let f = Fixture::playing(None, false).await;
    f.store_runtime(60 * SECOND).await;
    // Named again after nothing played, so the session reads the row again.
    let nothing = PlaybackProgressInfo {
        item_id: Uuid::nil(),
        ..f.report(None)
    };
    f.mgr.on_playback_progress(&nothing, false).await.unwrap();
    f.mgr
        .on_playback_progress(&f.report(Some(58 * SECOND)), false)
        .await
        .unwrap();
    for later in [1, 10] {
        let now = Instant::now() + Duration::from_secs(later);
        f.mgr.advance_positions(now).await;
        assert_eq!(f.positions().await.0, Some(59 * SECOND));
    }
}

/// An automated progress is announced as one, with the play session whose
/// transcode it keeps alive, clears the transcoding info only of a session
/// that does not transcode, marks the session active, and saves nothing:
/// neither the check-in nor the user's position.
#[rstest]
#[case::direct_play(PlayMethod::DirectPlay, false)]
#[case::transcode(PlayMethod::Transcode, true)]
#[tokio::test]
async fn an_automated_progress_is_announced_and_saves_nothing(
    #[case] play_method: PlayMethod,
    #[case] keeps_transcoding_info: bool,
) {
    let f = Fixture::playing(Some(0), false).await;
    f.store_runtime(3_600 * SECOND).await;
    let position = 600 * SECOND;
    f.mgr
        .on_playback_progress(
            &PlaybackProgressInfo {
                play_method,
                ..f.report(Some(position))
            },
            false,
        )
        .await
        .unwrap();
    f.mgr
        .report_transcoding_info("dev-auto", &TranscodingInfo::default())
        .await
        .unwrap();
    let before = f.session().await;
    assert_eq!(f.saved_position().await, Some(position), "the report");
    let progressed = record_event(&f.events, "PlaybackProgress");
    let mut heard = f.mgr.subscribe_session_events().expect("events");

    f.a_second_later().await;

    let progressed = progressed.lock().unwrap().clone();
    assert_eq!(progressed.len(), 1, "{progressed:?}");
    assert_eq!(progressed[0]["IsAutomated"], true);
    assert_eq!(progressed[0]["PlaySessionId"], "play-1");
    assert_eq!(progressed[0]["SessionId"], f.session_id.as_str());
    assert_eq!(progressed[0]["ItemId"], serde_json::json!(f.item_id));
    assert_eq!(progressed[0]["PositionTicks"], position + SECOND);
    assert_eq!(
        raised(&mut heard),
        [SessionEvent::PlaybackProgress { is_automated: true }]
    );
    let after = f.session().await;
    assert_eq!(after.transcoding_info.is_some(), keeps_transcoding_info);
    assert!(after.last_activity_date > before.last_activity_date);
    assert_eq!(after.last_playback_check_in, before.last_playback_check_in);
    assert_eq!(f.saved_position().await, Some(position));
}

/// `OnPlaybackProgress(info, isAutomated: true)` saves no user data (C# `if
/// (libraryItem is not null && !isAutomated)`); a client's report does.
#[rstest]
#[case::automated(true, 0)]
#[case::reported(false, 600 * SECOND)]
#[tokio::test]
async fn only_a_clients_report_saves_the_position(
    #[case] is_automated: bool,
    #[case] expected: i64,
) {
    let f = Fixture::playing(None, false).await;
    f.store_runtime(3_600 * SECOND).await;
    f.mgr
        .on_playback_progress(&f.report(Some(600 * SECOND)), is_automated)
        .await
        .unwrap();
    assert_eq!(f.saved_position().await, Some(expected));
}

/// `CheckForIdlePlayback_StopsAtLastClientReportedPosition`: the idle stop
/// saves what the client last reported, not where the estimate got to.
#[tokio::test]
async fn the_idle_stop_uses_the_reported_position() {
    let f = Fixture::playing(Some(123_456_789), false).await;
    let stopped = record_event(&f.events, "PlaybackStopped");
    f.a_second_later().await;
    let now = Utc::now();
    checked_in_at(&f.mgr, &f.session_id, now - chrono::Duration::minutes(6)).await;

    f.mgr.check_for_idle_playback(now).await;

    let stopped = stopped.lock().unwrap().clone();
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0]["PositionTicks"], 123_456_789);
}
