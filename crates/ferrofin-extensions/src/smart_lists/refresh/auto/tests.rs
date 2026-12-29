// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

use chrono::FixedOffset;
use ferrofin_model::dto::UpdateUserItemDataDto;
use rstest::rstest;

use super::super::tests::{runtime, temp_store};
use super::*;
use crate::smart_lists::factory::tests::{Harness, row};
use crate::smart_lists::model::{Expression, TimeSpan, UserPlaylistMapping};

/// One queued entry: list id, its users, and the trigger.
type Queued = (String, Option<Vec<String>>, RefreshTriggerType);

// ---- Transliterated from jellyfin-smartlists-plugin's
// `Jellyfin.Plugin.SmartLists.Tests/Services/Shared/AutoRefreshParentFavoriteTests.cs`
// (v12.3.1.0); the C# expected values are the oracle. ----

fn sets(expressions: Vec<Expression>) -> Vec<ExpressionSet> {
    vec![ExpressionSet::of(expressions)]
}

fn favorite(include: bool, only: bool) -> Expression {
    let mut rule = Expression::new("IsFavorite", "Equal", "true");
    if include {
        rule.include_parent_favorite = Some(true);
    }
    if only {
        rule.only_parent_favorite = Some(true);
    }
    rule
}

fn state(played: bool, play_count: i32, is_favorite: bool) -> UserDataState {
    UserDataState {
        played,
        play_count,
        is_favorite,
        last_played_date: None,
        last_updated: Utc::now(),
    }
}

fn empty() -> UserDataState {
    state(false, 0, false)
}

#[test]
fn uses_parent_favorite_true_only_for_is_favorite_rules_with_a_parent_flag() {
    assert!(uses_parent_favorite(Some(&sets(vec![favorite(
        true, false
    )]))));
    assert!(uses_parent_favorite(Some(&sets(vec![favorite(
        false, true
    )]))));
    assert!(!uses_parent_favorite(Some(&sets(vec![favorite(
        false, false
    )]))));
    let mut tags = Expression::new("Tags", "Equal", "Anime");
    tags.include_parent_tags = Some(true);
    assert!(!uses_parent_favorite(Some(&sets(vec![tags]))));
    assert!(!uses_parent_favorite(None));
    assert!(!uses_parent_favorite(Some(&[])));
    assert!(!uses_parent_favorite(Some(&[ExpressionSet::default()])));
}

#[test]
fn uses_parent_favorite_finds_the_option_in_any_rule_set() {
    let sets = vec![
        ExpressionSet::of(vec![Expression::new("Name", "Contains", "live")]),
        ExpressionSet::of(vec![favorite(true, false)]),
    ];
    assert!(uses_parent_favorite(Some(&sets)));
}

#[test]
fn is_parent_favorite_trigger_only_for_favorite_changes_on_folders() {
    // An album and a season are folders; a track is not.
    assert!(is_parent_favorite_trigger(true, true));
    // A leaf item is routed by its own media type already.
    assert!(!is_parent_favorite_trigger(false, true));
    // Marking a season played cannot change any parent-favorite state.
    assert!(!is_parent_favorite_trigger(true, false));
}

#[test]
fn favorite_may_have_changed_with_previous_state_is_exact() {
    let favorite = state(false, 0, true);
    let not_favorite = empty();
    assert!(favorite_may_have_changed(
        &favorite,
        Some(&not_favorite),
        UserDataSaveReason::UpdateUserRating
    ));
    assert!(favorite_may_have_changed(
        &not_favorite,
        Some(&favorite),
        UserDataSaveReason::UpdateUserRating
    ));
    // Played flipped, favorite didn't - whatever the save reason.
    assert!(!favorite_may_have_changed(
        &state(true, 0, false),
        Some(&not_favorite),
        UserDataSaveReason::TogglePlayed
    ));
    assert!(!favorite_may_have_changed(
        &not_favorite,
        Some(&not_favorite),
        UserDataSaveReason::UpdateUserRating
    ));
}

#[test]
fn favorite_may_have_changed_first_seen_counts_favorite_carrying_saves() {
    assert!(favorite_may_have_changed(
        &empty(),
        None,
        UserDataSaveReason::UpdateUserRating
    ));
    assert!(favorite_may_have_changed(
        &empty(),
        None,
        UserDataSaveReason::UpdateUserData
    ));
    assert!(favorite_may_have_changed(
        &state(false, 0, true),
        None,
        UserDataSaveReason::Import
    ));
    assert!(!favorite_may_have_changed(
        &empty(),
        None,
        UserDataSaveReason::TogglePlayed
    ));
    assert!(!favorite_may_have_changed(
        &state(true, 0, false),
        None,
        UserDataSaveReason::PlaybackFinished
    ));
}

#[rstest]
#[case(UserDataSaveReason::UpdateUserRating)]
#[case(UserDataSaveReason::TogglePlayed)]
#[case(UserDataSaveReason::UpdateUserData)]
fn is_relevant_first_user_data_event_explicit_edit_with_empty_state_is_relevant(
    #[case] reason: UserDataSaveReason,
) {
    assert!(is_relevant_first_user_data_event(&empty(), reason));
}

#[rstest]
#[case(UserDataSaveReason::PlaybackStart)]
#[case(UserDataSaveReason::PlaybackProgress)]
#[case(UserDataSaveReason::PlaybackFinished)]
#[case(UserDataSaveReason::Import)]
fn is_relevant_first_user_data_event_playback_or_import_with_empty_state_is_ignored(
    #[case] reason: UserDataSaveReason,
) {
    assert!(!is_relevant_first_user_data_event(&empty(), reason));
}

#[test]
fn is_relevant_first_user_data_event_meaningful_state_is_relevant_regardless() {
    assert!(is_relevant_first_user_data_event(
        &state(false, 0, true),
        UserDataSaveReason::Import
    ));
    assert!(is_relevant_first_user_data_event(
        &state(true, 0, false),
        UserDataSaveReason::PlaybackFinished
    ));
    assert!(is_relevant_first_user_data_event(
        &state(false, 1, false),
        UserDataSaveReason::PlaybackFinished
    ));
    let mut played_before = empty();
    played_before.last_played_date = Some(Utc::now());
    assert!(is_relevant_first_user_data_event(
        &played_before,
        UserDataSaveReason::PlaybackProgress
    ));
}

// ---- Ferrofin's own tables, from `AutoRefreshService`'s code ----

#[rstest]
#[case(AutoRefreshMode::Never, LibraryChangeType::Added, false)]
#[case(AutoRefreshMode::OnLibraryChanges, LibraryChangeType::Added, true)]
#[case(AutoRefreshMode::OnAllChanges, LibraryChangeType::Added, true)]
#[case(AutoRefreshMode::OnAllChanges, LibraryChangeType::Removed, false)]
#[case(AutoRefreshMode::OnLibraryChanges, LibraryChangeType::Updated, false)]
#[case(AutoRefreshMode::OnAllChanges, LibraryChangeType::Updated, true)]
fn which_changes_refresh_which_modes(
    #[case] mode: AutoRefreshMode,
    #[case] change: LibraryChangeType,
    #[case] expected: bool,
) {
    assert_eq!(should_refresh_for_change_type(mode, change), expected);
}

#[rstest]
#[case(Some(BaseItemKind::AudioBook), "Audio")]
#[case(Some(BaseItemKind::Trailer), "Video")]
#[case(Some(BaseItemKind::Movie), "Movie")]
#[case(Some(BaseItemKind::BoxSet), "Collection")]
#[case(Some(BaseItemKind::Season), "Season")]
#[case(Some(BaseItemKind::Folder), "Unknown")]
#[case(None, "Unknown")]
fn items_map_to_media_types_by_their_class(
    #[case] kind: Option<BaseItemKind>,
    #[case] expected: &str,
) {
    assert_eq!(media_type_for_kind(kind), expected);
}

#[test]
fn a_user_is_relevant_through_any_of_the_playlists_ties() {
    let user = Uuid::new_v4();
    let mut playlist = SmartPlaylistDto::new("Mine");
    assert!(!is_user_relevant_to_playlist(user, &playlist));
    playlist.all_users = true;
    assert!(is_user_relevant_to_playlist(user, &playlist));
    playlist.all_users = false;
    playlist.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: user.hyphenated().to_string().to_uppercase(),
        jellyfin_playlist_id: None,
    }]);
    assert!(is_user_relevant_to_playlist(user, &playlist));
    playlist.user_playlists = None;
    playlist.common.user_id = Some(user.simple().to_string());
    assert!(is_user_relevant_to_playlist(user, &playlist));
    playlist.common.user_id = None;
    let mut pinned = Expression::new("IsFavorite", "Equal", "true");
    pinned.user_id = Some(user.to_string());
    playlist.common.expression_sets = Some(sets(vec![pinned]));
    assert!(is_user_relevant_to_playlist(user, &playlist));
}

/// A user-data refresh is narrowed to its users unless a full one waits.
#[test]
fn batching_narrows_to_users_unless_a_full_refresh_waits() {
    let now = Utc::now();
    let (u1, u2) = (Uuid::new_v4(), Uuid::new_v4());
    let mut pending = Pending::default();
    pending.schedule("a", now, Some(u1));
    pending.schedule("a", now, Some(u2));
    pending.schedule("b", now, Some(u1));
    pending.schedule("b", now, None);
    pending.schedule("b", now, Some(u2));
    // Not due before the delay.
    assert_eq!(pending.take_ready(now).0, Vec::<String>::new());
    let (mut ready, users) = pending.take_ready(now + BATCH_DELAY);
    ready.sort();
    assert_eq!(ready, vec!["a", "b"]);
    assert_eq!(
        users.get("a"),
        Some(&vec![u1.simple().to_string(), u2.simple().to_string()])
    );
    assert!(!users.contains_key("b"), "a full refresh covers every user");
    assert_eq!(
        pending.take_ready(now + BATCH_DELAY).0,
        Vec::<String>::new()
    );
}

/// Past the cap, the oldest quarter of the states goes.
#[test]
fn the_user_data_state_cache_evicts_its_oldest_quarter() {
    let base = Utc::now();
    let mut states = HashMap::new();
    for i in 0..=MAX_USER_DATA_CACHE_SIZE {
        let mut s = empty();
        s.last_updated = base + chrono::TimeDelta::seconds(i64::try_from(i).expect("i"));
        states.insert((Uuid::from_u128(i as u128), Uuid::nil()), s);
    }
    evict_oldest_quarter(&mut states);
    assert_eq!(states.len(), MAX_USER_DATA_CACHE_SIZE + 1 - 250);
    assert!(!states.contains_key(&(Uuid::from_u128(0), Uuid::nil())));
    assert!(states.contains_key(&(Uuid::from_u128(250), Uuid::nil())));
}

// ---- The service over a store, the catalog and the user data ----

struct Setup {
    h: Harness,
    user: Uuid,
    store: Arc<SmartListStore>,
    runtime: super::super::RefreshRuntime,
    remover: Arc<super::super::tests::RecordingRemover>,
    _dir: tempfile::TempDir,
}

impl Setup {
    async fn new(enabled: bool) -> Self {
        let h = Harness::new().await;
        let user = h.user("ana").await;
        let (store, dir) = temp_store();
        let (runtime, _, remover) = runtime(&h, &store, enabled);
        Self {
            h,
            user,
            store,
            runtime,
            remover,
            _dir: dir,
        }
    }

    fn auto(&self) -> &Arc<AutoRefreshService> {
        &self.runtime.auto
    }

    /// A saved playlist of `media_types` for the user, refreshing on `mode`.
    fn playlist(
        &self,
        name: &str,
        media_types: &[&str],
        mode: AutoRefreshMode,
    ) -> SmartPlaylistDto {
        let mut playlist = SmartPlaylistDto::new(name);
        playlist.common.id = Some(Uuid::new_v4().to_string());
        playlist.common.media_types = media_types.iter().map(|m| (*m).to_owned()).collect();
        playlist.common.auto_refresh = mode;
        playlist.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: self.user.simple().to_string(),
            jellyfin_playlist_id: None,
        }]);
        self.store.save_playlist(playlist).expect("save")
    }

    /// The queued entries, by list id, with their users.
    fn queued(&self) -> Vec<Queued> {
        let queue = &self.runtime.queue;
        let mut out = Vec::new();
        let mut drained = Vec::new();
        // Read without running: the queue keeps its entries in order.
        while queue.queue_count() > 0 {
            let entry = queue.entries().pop_front().expect("entry");
            out.push((
                entry.list_id.clone(),
                entry.triggering_user_ids.clone(),
                entry.trigger_type,
            ));
            drained.push(entry);
        }
        for entry in drained {
            queue.entries().push_back(entry);
        }
        out
    }

    fn flush(&self) {
        self.auto().process_pending_batch_refreshes(
            Utc::now() + BATCH_DELAY + chrono::TimeDelta::seconds(1),
        );
    }
}

fn id_of(list: &SmartPlaylistDto) -> String {
    list.common.id.clone().expect("id")
}

/// An added movie queues the movie playlists that refresh on library
/// changes, after the batch delay; an update only the ones refreshing on
/// every change.
#[tokio::test]
async fn library_changes_queue_the_lists_they_may_affect() {
    let s = Setup::new(true).await;
    let on_add = s.playlist("On add", &["Movie"], AutoRefreshMode::OnLibraryChanges);
    let on_all = s.playlist("On all", &["Movie"], AutoRefreshMode::OnAllChanges);
    let _episodes = s.playlist("Episodes", &["Episode"], AutoRefreshMode::OnAllChanges);
    let _never = s.playlist("Never", &["Movie"], AutoRefreshMode::Never);
    s.auto().initialize_rule_cache();
    let movie = Uuid::new_v4();
    s.h.save(row(movie, BaseItemKind::Movie, "A Movie")).await;

    s.auto().items_changed(&[movie], &[], &[], &[]).await;
    assert!(s.queued().is_empty(), "batched");
    s.flush();
    let mut queued: Vec<String> = s.queued().into_iter().map(|q| q.0).collect();
    queued.sort();
    let mut expected = vec![id_of(&on_add), id_of(&on_all)];
    expected.sort();
    assert_eq!(queued, expected);
    assert!(
        s.queued()
            .iter()
            .all(|q| q.1.is_none() && q.2 == RefreshTriggerType::Auto)
    );

    let s = Setup::new(true).await;
    let _on_add = s.playlist("On add", &["Movie"], AutoRefreshMode::OnLibraryChanges);
    let on_all = s.playlist("On all", &["Movie"], AutoRefreshMode::OnAllChanges);
    s.auto().initialize_rule_cache();
    s.h.save(row(movie, BaseItemKind::Movie, "A Movie")).await;
    s.auto().items_changed(&[], &[movie], &[], &[]).await;
    s.flush();
    assert_eq!(
        s.queued().into_iter().map(|q| q.0).collect::<Vec<_>>(),
        vec![id_of(&on_all)]
    );
    // A removal refreshes nothing.
    s.auto().items_changed(&[], &[], &[movie], &[]).await;
    s.flush();
    assert_eq!(s.queued().len(), 1);
}

/// Before the cache is built, every list is checked instead.
#[tokio::test]
async fn without_the_cache_every_list_is_checked() {
    let s = Setup::new(true).await;
    let on_add = s.playlist("On add", &["Movie"], AutoRefreshMode::OnLibraryChanges);
    let _episodes = s.playlist("Episodes", &["Episode"], AutoRefreshMode::OnAllChanges);
    let movie = Uuid::new_v4();
    s.h.save(row(movie, BaseItemKind::Movie, "A Movie")).await;
    s.auto().items_changed(&[movie], &[], &[], &[]).await;
    s.flush();
    assert_eq!(
        s.queued().into_iter().map(|q| q.0).collect::<Vec<_>>(),
        vec![id_of(&on_add)]
    );
}

/// The cache follows a list's edits and deletion.
#[tokio::test]
async fn the_rule_cache_follows_the_lists() {
    let s = Setup::new(true).await;
    s.auto().initialize_rule_cache();
    let mut list = s.playlist("Later", &["Movie"], AutoRefreshMode::OnLibraryChanges);
    let movie = Uuid::new_v4();
    s.h.save(row(movie, BaseItemKind::Movie, "A Movie")).await;
    // Saved after the cache was built, and not yet filed.
    s.auto().items_changed(&[movie], &[], &[], &[]).await;
    s.flush();
    assert_eq!(s.queued(), Vec::<Queued>::new());
    s.auto().update_playlist_in_cache(&list);
    s.auto().items_changed(&[movie], &[], &[], &[]).await;
    s.flush();
    assert_eq!(s.queued().len(), 1);
    s.runtime.queue.entries().clear();
    list.common.media_types = vec!["Episode".to_owned()];
    let list = s.store.save_playlist(list).expect("save");
    s.auto().update_playlist_in_cache(&list);
    s.auto().items_changed(&[movie], &[], &[], &[]).await;
    s.flush();
    assert_eq!(s.queued(), Vec::<Queued>::new());
    s.auto().remove_playlist_from_cache(&id_of(&list));
    assert!(lock(&s.auto().rules).playlists.is_empty());
}

/// Playlists and box sets do not trigger other lists.
#[tokio::test]
async fn containers_trigger_no_refresh() {
    let s = Setup::new(true).await;
    s.playlist(
        "Everything",
        &["Playlist", "Collection"],
        AutoRefreshMode::OnAllChanges,
    );
    s.auto().initialize_rule_cache();
    let (playlist, box_set) = (Uuid::new_v4(), Uuid::new_v4());
    s.h.save(row(playlist, BaseItemKind::Playlist, "P")).await;
    s.h.save(row(box_set, BaseItemKind::BoxSet, "B")).await;
    s.auto()
        .items_changed(&[playlist, box_set], &[], &[], &[])
        .await;
    s.flush();
    assert_eq!(s.queued(), Vec::<Queued>::new());
}

/// While the plugin is off, nothing is queued.
#[tokio::test]
async fn a_disabled_plugin_queues_nothing() {
    let s = Setup::new(false).await;
    s.playlist("On add", &["Movie"], AutoRefreshMode::OnLibraryChanges);
    s.auto().initialize_rule_cache();
    let movie = Uuid::new_v4();
    s.h.save(row(movie, BaseItemKind::Movie, "A Movie")).await;
    s.auto().items_changed(&[movie], &[], &[], &[]).await;
    s.flush();
    assert_eq!(s.queued(), Vec::<Queued>::new());
}

/// A favorite toggle queues the user's playlists that refresh on every
/// change, narrowed to that user; a repeat of the same state does not.
#[tokio::test]
async fn a_user_data_change_queues_the_users_lists() {
    let s = Setup::new(true).await;
    let on_all = s.playlist("Favorites", &["Movie"], AutoRefreshMode::OnAllChanges);
    let _on_add = s.playlist("Added", &["Movie"], AutoRefreshMode::OnLibraryChanges);
    s.auto().initialize_rule_cache();
    let movie = Uuid::new_v4();
    s.h.save(row(movie, BaseItemKind::Movie, "A Movie")).await;
    s.h.play(
        s.user,
        movie,
        UpdateUserItemDataDto {
            is_favorite: Some(true),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
    let listener = &s.runtime.user_data_listener;
    listener
        .user_data_saved(s.user, movie, UserDataSaveReason::UpdateUserRating)
        .await
        .expect("saved");
    s.flush();
    assert_eq!(
        s.queued(),
        vec![(
            id_of(&on_all),
            Some(vec![s.user.simple().to_string()]),
            RefreshTriggerType::Auto
        )]
    );
    s.runtime.queue.entries().clear();
    // The same state again is a progress report.
    listener
        .user_data_saved(s.user, movie, UserDataSaveReason::PlaybackProgress)
        .await
        .expect("saved");
    s.flush();
    assert_eq!(s.queued(), Vec::<Queued>::new());
}

/// Favoriting a folder also queues the lists that read parent favorites.
#[tokio::test]
async fn a_favorite_folder_queues_the_parent_favorite_lists() {
    let s = Setup::new(true).await;
    let mut tracks = SmartPlaylistDto::new("Favorite albums' tracks");
    tracks.common.id = Some(Uuid::new_v4().to_string());
    tracks.common.media_types = vec!["Audio".to_owned()];
    tracks.common.auto_refresh = AutoRefreshMode::OnAllChanges;
    tracks.common.expression_sets = Some(sets(vec![favorite(true, false)]));
    tracks.all_users = true;
    let tracks = s.store.save_playlist(tracks).expect("save");
    s.auto().initialize_rule_cache();
    let album = Uuid::new_v4();
    let mut album_row = row(album, BaseItemKind::MusicAlbum, "Kind of Blue");
    album_row.is_folder = true;
    s.h.save(album_row).await;
    s.h.play(
        s.user,
        album,
        UpdateUserItemDataDto {
            is_favorite: Some(true),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
    s.runtime
        .user_data_listener
        .user_data_saved(s.user, album, UserDataSaveReason::UpdateUserRating)
        .await
        .expect("saved");
    s.flush();
    assert_eq!(
        s.queued().into_iter().map(|q| q.0).collect::<Vec<_>>(),
        vec![id_of(&tracks)]
    );
}

fn daily(hours: i64, minutes: i64) -> Schedule {
    Schedule {
        trigger: ScheduleTrigger::Daily,
        time: Some(TimeSpan::from_hms(hours, minutes, 0)),
        ..Schedule::default()
    }
}

/// The quarter-hour check queues the enabled lists whose schedules are due.
#[tokio::test]
async fn due_schedules_are_queued_as_scheduled_refreshes() {
    let s = Setup::new(true).await;
    let mut due = s.playlist("Due", &["Movie"], AutoRefreshMode::Never);
    due.common.schedules = Some(vec![daily(8, 0)]);
    let due = s.store.save_playlist(due).expect("save");
    let mut later = s.playlist("Later", &["Movie"], AutoRefreshMode::Never);
    later.common.schedules = Some(vec![daily(20, 0)]);
    s.store.save_playlist(later).expect("save");
    let mut off = s.playlist("Off", &["Movie"], AutoRefreshMode::Never);
    off.common.schedules = Some(vec![daily(8, 0)]);
    off.common.enabled = false;
    s.store.save_playlist(off).expect("save");
    let local = FixedOffset::east_opt(3600).expect("offset");
    let now = DateTime::parse_from_rfc3339("2026-05-01T07:00:00Z")
        .expect("now")
        .with_timezone(&Utc);
    s.auto().check_scheduled_refreshes(now, &local).await;
    assert_eq!(
        s.queued(),
        vec![(id_of(&due), None, RefreshTriggerType::Scheduled)]
    );
}

/// A schedule that throws ends the check: nothing is queued that quarter.
#[tokio::test]
async fn a_broken_schedule_ends_the_check() {
    let s = Setup::new(true).await;
    let mut due = s.playlist("Due", &["Movie"], AutoRefreshMode::Never);
    due.common.schedules = Some(vec![daily(7, 0)]);
    s.store.save_playlist(due).expect("save");
    let mut broken = s.playlist("Broken", &["Movie"], AutoRefreshMode::Never);
    broken.common.schedules = Some(vec![Schedule {
        trigger: ScheduleTrigger::Interval,
        interval: Some(TimeSpan::from_hms(0, 0, 30)),
        ..Schedule::default()
    }]);
    s.store.save_playlist(broken).expect("save");
    let now = DateTime::parse_from_rfc3339("2026-05-01T07:00:00Z")
        .expect("now")
        .with_timezone(&Utc);
    s.auto().check_scheduled_refreshes(now, &Utc).await;
    assert_eq!(s.queued(), Vec::<Queued>::new());
}

fn visibility(action: ScheduleAction, hours: i64) -> Schedule {
    Schedule {
        action: Some(action),
        ..daily(hours, 0)
    }
}

/// A due Enable enables the list and queues it; a due Disable deletes its
/// playlists and disables it; Enable wins when both are due.
#[tokio::test]
async fn visibility_schedules_enable_and_disable_lists() {
    let s = Setup::new(true).await;
    let mut to_enable = s.playlist("Morning", &["Movie"], AutoRefreshMode::Never);
    to_enable.common.enabled = false;
    to_enable.common.visibility_schedules = Some(vec![visibility(ScheduleAction::Enable, 8)]);
    let to_enable = s.store.save_playlist(to_enable).expect("save");
    let mut to_disable = s.playlist("Night", &["Movie"], AutoRefreshMode::Never);
    to_disable.common.visibility_schedules = Some(vec![visibility(ScheduleAction::Disable, 8)]);
    let to_disable = s.store.save_playlist(to_disable).expect("save");
    let mut both = s.playlist("Both", &["Movie"], AutoRefreshMode::Never);
    both.common.visibility_schedules = Some(vec![
        visibility(ScheduleAction::Disable, 8),
        visibility(ScheduleAction::Enable, 8),
    ]);
    let both = s.store.save_playlist(both).expect("save");
    let now = DateTime::parse_from_rfc3339("2026-05-01T08:00:00Z")
        .expect("now")
        .with_timezone(&Utc);
    s.auto().apply_visibility_schedules(now, &Utc).await;
    let stored = |list: &SmartPlaylistDto| {
        s.store
            .get_playlist(Uuid::parse_str(&id_of(list)).expect("id"))
            .expect("stored")
    };
    assert!(stored(&to_enable).common.enabled);
    assert!(!stored(&to_disable).common.enabled);
    assert!(stored(&both).common.enabled);
    assert_eq!(
        *s.remover.removed.lock().expect("removed"),
        vec![id_of(&to_disable)]
    );
    assert_eq!(
        s.queued(),
        vec![(id_of(&to_enable), None, RefreshTriggerType::Scheduled)]
    );
}

/// A due Disable deletes a collection's box set and disables it; one
/// without a box set is only disabled.
#[tokio::test]
async fn visibility_schedules_disable_collections() {
    let s = Setup::new(true).await;
    let save = |name: &str, box_set: Option<&str>| {
        let mut collection = SmartCollectionDto::new(name);
        collection.common.id = Some(Uuid::new_v4().to_string());
        collection.common.user_id = Some(s.user.simple().to_string());
        collection.common.visibility_schedules = Some(vec![visibility(ScheduleAction::Disable, 8)]);
        collection.jellyfin_collection_id = box_set.map(str::to_owned);
        s.store.save_collection(collection).expect("save")
    };
    let with_box = save("Shown", Some(&Uuid::new_v4().simple().to_string()));
    let without = save("Hidden", None);
    let now = DateTime::parse_from_rfc3339("2026-05-01T08:00:00Z")
        .expect("now")
        .with_timezone(&Utc);
    s.auto().apply_visibility_schedules(now, &Utc).await;
    let stored = |c: &SmartCollectionDto| {
        let id = c.common.id.as_deref().expect("id");
        s.store
            .get_collection(Uuid::parse_str(id).expect("id"))
            .expect("stored")
    };
    assert!(!stored(&with_box).common.enabled);
    assert_eq!(stored(&with_box).jellyfin_collection_id, None);
    assert!(!stored(&without).common.enabled);
    assert_eq!(
        *s.remover.removed.lock().expect("removed"),
        vec![with_box.common.id.clone().expect("id")]
    );
}

/// The timer reports itself running once started, and a restart keeps it so.
#[tokio::test]
async fn the_schedule_timer_reports_its_state() {
    let s = Setup::new(true).await;
    assert!(!s.auto().is_schedule_timer_running());
    assert_eq!(s.auto().next_scheduled_check_time(), None);
    s.auto().start().expect("start");
    assert!(s.auto().is_schedule_timer_running());
    let next = s.auto().next_scheduled_check_time().expect("next");
    assert!(next > Utc::now());
    s.auto().restart_schedule_timer().expect("restart");
    assert!(s.auto().is_schedule_timer_running());
    s.auto().stop();
    assert!(!s.auto().is_schedule_timer_running());
}
