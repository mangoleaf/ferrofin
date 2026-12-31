//! [`FerrofinSessionManager`] — the concrete [`SessionManager`] over injected
//! siblings + in-memory session state.
//!
//! Port of `Emby.Server.Implementations.Session.SessionManager` (the largest
//! implementation in the crate, ~81K of C#). It owns the **in-memory**
//! `SessionInfo` table (the C# `_activeConnections` `ConcurrentDictionary`),
//! reports playback through the injected [`UserDataManager`], and broadcasts
//! server → client messages to each session's client (see below).
//!
//! ## Port rules applied
//! - **Sibling managers are injected** (`Arc<dyn _>`): [`UserManager`],
//!   [`DeviceManager`], [`UserDataManager`], [`LibraryManager`], [`DtoService`]
//!   and the [`EventManager`] publish seam. The `IMusicManager` (instant-mix
//!   `SendPlayCommand`) and `IMediaSourceManager` (closing live streams, and
//!   the media source a `NowPlayingItem` shows) are attached with
//!   `with_music_manager` and `with_media_sources`. A session's
//!   `UserPrimaryImageTag` is the [`UserManager`]'s, which owns the profile
//!   image.
//! - **The domain `SessionInfo` is modelled here**, not in `ferrofin-traits`
//!   (whose reads surface the [`SessionInfoDto`] wire type). It is a private
//!   in-memory struct; `session_info_to_dto` maps it to the DTO on read.
//! - **Message broadcast collapses to pre-serialized JSON** (the trait takes a
//!   `&str` payload). A broadcast serializes a small `{ MessageType, Data }`
//!   envelope once and hands it to each session's sink on the
//!   `SessionMessageBus`, which `ferrofin-api`'s `/socket` handler registers.
//!   The `SessionControllers`/`WebSocketController` indirection of the C#
//!   collapses into "the session has a sink on the bus".
//! - **`AuthenticationResult`** now lands in `ferrofin-model`; the authenticate
//!   methods return an [`AuthenticationResultData`] (the user's DTO, the
//!   [`SessionInfoDto`] and the minted access token) from which the API layer
//!   assembles the wire envelope. The access token is minted via
//!   [`DeviceManager`].
//! - **The idle and inactive checks** (`StartCheckTimers`) run from
//!   [`FerrofinSessionManager::run_playback_checks`], which the composition root
//!   starts with the host and aborts with it: a session playing without a
//!   check-in for five minutes is stopped, and with `InactiveSessionThreshold`
//!   set, a session paused past it is told to stop.
//! - **Automatic progress** (`SessionInfo.StartAutomaticProgress`): a playing
//!   session's position advances by a second each second between its client's
//!   reports. One loop, [`FerrofinSessionManager::run_automatic_progress`],
//!   started and aborted with the host like the checks above, serves every
//!   session in place of upstream's timer per session.
//! - **The session pool is evicted where upstream evicts it, and also on an
//!   idle timer** (a divergence, owner decision on gl-1267, 2026-11-05):
//!   [`SessionManager::report_session_ended`] (`/Sessions/Logout`),
//!   [`SessionManager::close_if_needed`] (the C#
//!   `WebSocketController.OnConnectionClosed` -> `CloseIfNeededAsync` path the
//!   API layer's `/socket` handler calls when a session's last socket closes)
//!   and [`SessionManager::logout`], as upstream; and
//!   [`FerrofinSessionManager::evict_idle_sessions`], which the one-minute loop
//!   runs: a session with no live socket, nothing playing and no request for
//!   longer than the `session_idle_hours` setting ends through the
//!   socket-close path. Upstream keeps a socketless session until the server
//!   restarts (`/Sessions` filters the stale ones by `activeWithinSeconds`),
//!   so a client that sends a new `DeviceId` on every run grew the pool
//!   without bound. The device manager's capabilities map stays unpruned, as
//!   upstream's `_capabilitiesMap` (owner decision, 2026-11-06).
//! - **Exceptions → `Result<_, ServiceError>`**: `SecurityException` /
//!   `AuthenticationException` → [`ServiceError::Unauthorized`]; a missing
//!   session / user → [`ServiceError::NotFound`]; bad arguments →
//!   [`ServiceError::InvalidInput`].

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use ferrofin_db::Database;
use ferrofin_db::cluster_sessions::{self, SessionRecord};
use ferrofin_db::entities::base_items::{BaseItemEntity, presentation_key, relation_id};
use ferrofin_db::entities::security::DeviceEntity;
use ferrofin_db::entities::series_episodes::series_episode_rows;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::PermissionKind;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::{BaseItemDto, MediaSourceInfo, SessionInfoDto, SortOrder};
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_model::querying::ItemFields;
use ferrofin_model::secret::Secret;
use ferrofin_model::session::{
    ClientCapabilities, GeneralCommand, GeneralCommandType, MessageCommand, PlayCommand,
    PlayMethod, PlayRequest, PlaybackProgressInfo, PlaybackStartInfo, PlaybackStopInfo,
    PlayerStateInfo, PlaystateCommand, PlaystateRequest, QueueItem, SessionMessageType,
    SessionUserInfo, TranscodingInfo,
};
use ferrofin_util::shuffle_extensions::shuffle;
use ferrofin_util::string_extensions::{equals_ordinal_ignore_case, ordinal_ignore_case_key};

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::devices::{DeviceManager, DeviceQuery};
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::events::EventManager;
use ferrofin_traits::library::{
    LibraryManager, MediaSourceManager, MusicManager, UserDataManager, UserManager,
};
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::session::{
    AuthenticationRequest, AuthenticationResultData, SessionEvent, SessionManager, SessionSummary,
};
use ferrofin_traits::session_bus::SessionMessageBus;
use ferrofin_util::ticks::{TICKS_PER_MS, TICKS_PER_SECOND};

use crate::db_error::db_err;
use crate::media_source_manager::stream_key;
use crate::user_entity_ext::{cached_permission, has_permission};

/// How long a user's `LastActivityDate` stands before session activity
/// stamps it again (`SessionManager.cs:265`, `TotalSeconds > 60`). Upstream
/// hardcodes it, with no setting.
const USER_ACTIVITY_STAMP_INTERVAL: chrono::TimeDelta = chrono::TimeDelta::seconds(60);

/// How long a session must have been idle for a request on it to raise
/// [`SessionEvent::SessionActivity`] (`SessionManager.cs:281`,
/// `TotalSeconds > 10`). Upstream hardcodes it, with no setting.
const SESSION_ACTIVITY_INTERVAL: chrono::TimeDelta = chrono::TimeDelta::seconds(10);

/// Capacity of the [`SessionEvent`] broadcast; a fixed constant, not a setting
/// (owner decision).
///
/// The exact value does not matter much. A `Sessions` subscriber drains every
/// queued event on each wake and sends at most one snapshot, and a subscriber
/// that falls further behind than this sees `Lagged`, which it treats as a
/// forced send: overflow costs one extra snapshot and loses no state, because
/// the snapshot is rebuilt from the session pool, never from the events. 64 is
/// the capacity the scheduled-task broadcast already uses.
const SESSION_EVENT_CAPACITY: usize = 64;

/// The default device name applied when a client reports an empty one (C#
/// `CreateSessionInfo` → `"Network Device"`).
const DEFAULT_DEVICE_NAME: &str = "Network Device";

/// The idle-session window until the playback loop says otherwise: the server
/// default of `session_idle_hours` (24 h). The window a request pushes
/// `FerrofinSessions.ExpiresAtMs` out by.
const DEFAULT_IDLE_SESSION_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// How long a pod's socket ownership lasts without a heartbeat (design section
/// 4.2: 60 s). Past it any pod clears the owner; the session row itself lives
/// until its idle window.
const OWNER_TTL_MS: i64 = 60_000;

/// How often each pod refreshes its session ownership rows. Comfortably below
/// [`OWNER_TTL_MS`] so a live pod's ownership never lapses between beats.
pub const SESSION_HEARTBEAT_PERIOD: std::time::Duration = std::time::Duration::from_secs(20);

/// The fields C# `SessionManager.GetItemInfo` removes from the all-fields set
/// for the item a session shows, in its order (it removes `People` twice).
/// `MediaStreams` comes back from the reported media source
/// ([`FerrofinSessionManager::get_item_info`]).
const ITEM_INFO_EXCLUDED_FIELDS: [ItemFields; 22] = [
    ItemFields::CanDelete,
    ItemFields::CanDownload,
    ItemFields::ChildCount,
    ItemFields::CustomRating,
    ItemFields::DateLastMediaAdded,
    ItemFields::DateLastRefreshed,
    ItemFields::DateLastSaved,
    ItemFields::DisplayPreferencesId,
    ItemFields::Etag,
    ItemFields::ItemCounts,
    ItemFields::MediaSourceCount,
    ItemFields::MediaStreams,
    ItemFields::MediaSources,
    ItemFields::People,
    ItemFields::PlayAccess,
    ItemFields::ProductionLocations,
    ItemFields::RecursiveItemCount,
    ItemFields::RemoteTrailers,
    ItemFields::SeasonUserData,
    ItemFields::Settings,
    ItemFields::SortName,
    ItemFields::Tags,
];

/// The options C# `GetItemInfo` builds once and keeps
/// (`_itemInfoDtoOptions`): every field but [`ITEM_INFO_EXCLUDED_FIELDS`],
/// and no program recording info.
static ITEM_INFO_DTO_OPTIONS: LazyLock<DtoOptions> = LazyLock::new(|| {
    let mut options = DtoOptions {
        add_program_recording_info: false,
        ..DtoOptions::default()
    };
    options
        .fields
        .retain(|field| !ITEM_INFO_EXCLUDED_FIELDS.contains(field));
    options
});

/// What a start or progress report says is playing, from which the session's
/// `NowPlayingItem` is built.
#[derive(Clone, PartialEq, Eq)]
#[allow(clippy::struct_field_names)] // the report's `ItemId`, `MediaSourceId`, `LiveStreamId`
struct NowPlaying {
    item_id: Uuid,
    /// The reported `MediaSourceId`, as stored.
    media_source_id: Option<String>,
    /// The reported `LiveStreamId`, as stored.
    live_stream_id: Option<String>,
}

impl NowPlaying {
    /// What a start or progress report says is playing.
    fn of(report: &PlaybackProgressInfo) -> Self {
        Self {
            item_id: report.item_id,
            media_source_id: report.media_source_id.clone(),
            live_stream_id: report.live_stream_id.clone(),
        }
    }
}

/// What a session shows as playing (C# `SessionInfo.NowPlayingItem`): the
/// library item a start or progress report named, as that report read its
/// row, and the item built from it; or the `Item` the report carried, shown
/// as sent (gl-1062).
///
/// Upstream's report builds the item before it returns. Here the first
/// listing of the sessions that shows it builds it
/// ([`FerrofinSessionManager::shown_now_playing_item`]), listings at the same
/// moment share that one build, and later ones copy it, so a report builds
/// nothing and a session nobody lists costs no build at all (gl-1242, an
/// accepted divergence the owner chose on 2026-11-04). The item's own fields
/// are the report's row; what the build reads beside it (the media source's
/// streams, images, chapters) is what the first listing finds.
struct NowPlayingItem {
    report: NowPlaying,
    /// The library item the report's `ItemId` names, as the report read its
    /// row (C# `FullNowPlayingItem`): `None` only for a reported `Item` the
    /// library does not have.
    row: Option<BaseItemEntity>,
    /// The `Item` the report carried, shown as sent in place of an item built
    /// from `row` (C# `session.NowPlayingItem = info.Item`).
    reported: Option<Arc<BaseItemDto>>,
    /// The built item, once a listing has built it: `None` when the build
    /// failed.
    built: tokio::sync::OnceCell<Option<Arc<BaseItemDto>>>,
}

impl NowPlayingItem {
    /// What a start or progress report shows (C# `UpdateNowPlayingItem`'s
    /// `info.Item`): the `Item` it carried, as sent; else, with `row`, the
    /// library item its `ItemId` names, the `Item` an earlier report carried
    /// that the session shows under that id (`shown`; `info.Item = current`),
    /// or the item built from `row`, not built yet; `None` with neither `Item`
    /// nor `row`.
    fn of(
        info: &PlaybackProgressInfo,
        row: Option<BaseItemEntity>,
        shown: Option<Arc<BaseItemDto>>,
    ) -> Option<Arc<Self>> {
        let reported = if let Some(item) = &info.item {
            Some(Arc::new(item.clone()))
        } else {
            row.as_ref()?;
            shown
        };
        Some(Arc::new(Self {
            report: NowPlaying::of(info),
            row,
            reported,
            built: tokio::sync::OnceCell::new(),
        }))
    }

    /// C# `NowPlayingItem.Id`: a reported `Item`'s own id, else the item the
    /// report names.
    fn item_id(&self) -> Uuid {
        self.reported
            .as_ref()
            .map_or(self.report.item_id, |item| item.id)
    }

    /// The shown item's name, for the log lines (C# `info.Item.Name`).
    fn name(&self) -> Option<&str> {
        match &self.reported {
            Some(item) => item.name.as_deref(),
            None => self.row.as_ref().and_then(|row| row.name.as_deref()),
        }
    }

    /// The shown item as a playback event's `MediaInfo` (C#
    /// `MediaInfo = info.Item`).
    fn media_info(&self) -> Option<serde_json::Value> {
        match &self.reported {
            Some(item) => Some(reported_media_info(item)),
            None => self.row.as_ref().map(playback_media_info),
        }
    }

    /// The shown item's runtime (C# `info.Item.RunTimeTicks`): until a listing
    /// builds the item, its library row's.
    fn run_time_ticks(&self) -> Option<i64> {
        let shown = self
            .reported
            .as_ref()
            .or_else(|| self.built.get().and_then(Option::as_ref));
        match shown {
            Some(item) => item.run_time_ticks,
            None => self.row.as_ref().and_then(|row| row.run_time_ticks),
        }
    }

    /// Whether its build ran and failed: the session shows no item until a
    /// report names the item again.
    fn failed(&self) -> bool {
        matches!(self.built.get(), Some(None))
    }
}

/// The in-memory session-state object the C# `SessionInfo` domain class becomes.
///
/// Deliberately **not** in `ferrofin-traits` (its reads surface the wire
/// [`SessionInfoDto`]). Holds the mutable per-session state; the session's
/// socket is its sink on the [`SessionMessageBus`]. Cheaply cloneable
/// snapshots feed [`session_info_to_dto`].
#[derive(Clone)]
struct SessionInfo {
    /// The stable session id (MD5 of `app + deviceId`, hex, matching C#).
    id: String,
    user_id: Uuid,
    user_name: Option<String>,
    client: Option<String>,
    device_id: String,
    device_name: Option<String>,
    application_version: Option<String>,
    remote_end_point: Option<String>,
    server_id: Option<String>,
    has_custom_device_name: bool,
    last_activity_date: DateTime<Utc>,
    /// When a playback report last checked in (C# `LastPlaybackCheckIn`):
    /// .NET's `DateTime.MinValue` until the first start or non-automated
    /// progress report stamps it.
    last_playback_check_in: DateTime<Utc>,
    /// The position that check-in reported (C#
    /// `LastPlaybackCheckInPositionTicks`), which automatic progress leaves
    /// alone: the idle stop saves it, not the estimate in `play_state`.
    last_playback_check_in_position_ticks: Option<i64>,
    last_paused_date: Option<DateTime<Utc>>,
    now_playing_item_id: Option<Uuid>,
    /// The item the session shows as playing (C# `SessionInfo.NowPlayingItem`):
    /// set by the report that first names the item, kept while reports name it
    /// again (`UpdateNowPlayingItem`), and built by the first listing that
    /// shows it ([`NowPlayingItem`]). Cleared on stop (`RemoveNowPlayingItem`).
    /// `None` while nothing plays.
    now_playing_item: Option<Arc<NowPlayingItem>>,
    /// The session's `PlayState` (C# `SessionInfo.PlayState`): what the last
    /// start or progress report said (`UpdateNowPlayingItem`), reset on stop
    /// (`RemoveNowPlayingItem`). The idle stop reports its `MediaSourceId`, and
    /// its `LiveStreamId` is released when the session's last socket closes.
    play_state: PlayerStateInfo,
    /// C# `PlaylistItemId`: the last start, progress or stop report's.
    playlist_item_id: Option<String>,
    /// C# `NowPlayingQueue`: the queue the last stop that reported one sent.
    now_playing_queue: Vec<QueueItem>,
    /// The item the session reports viewing (C# `NowViewingItem`), as
    /// [`FerrofinSessionManager::get_item_info`] builds it.
    now_viewing_item: Option<Arc<BaseItemDto>>,
    /// C# `UserPrimaryImageTag`: the user's profile-image tag, stamped on
    /// every request on the session (`GetSessionInfo`).
    user_primary_image_tag: Option<String>,
    additional_users: Vec<SessionUserInfo>,
    capabilities: ClientCapabilities,
    /// C# `TranscodingInfo`: what the transcode the session runs is doing, set
    /// and cleared through `set_device_transcoding_info`.
    transcoding_info: Option<TranscodingInfo>,
    /// The running automatic progress (C# `_progressTimer` with
    /// `_lastProgressInfo`): started over by each check-in, `None` while
    /// nothing plays or the client reported a pause.
    automatic_progress: Option<AutomaticProgress>,
    /// Set by a request touch: the idle window to add to the database clock
    /// when the row is written. Process-local, never stored.
    pending_idle_window_ms: Option<i64>,
    /// The optimistic-concurrency version of the session's `FerrofinSessions`
    /// row. 0 in the in-memory table on SQLite, which has no row.
    row_version: i64,
    /// The pod holding the session's live socket(s), as the row last said.
    owner_instance_id: Option<String>,
    /// When that ownership lapses, in database milliseconds (0 = unowned).
    owner_expires_at_ms: i64,
    /// How many sockets the owner holds.
    socket_count: i64,
    /// When the session goes idle, in database milliseconds.
    expires_at_ms: i64,
    /// The last heartbeat, in database milliseconds.
    heartbeat_at_ms: i64,
}

/// A session's automatic progress between two check-ins.
#[derive(Clone)]
struct AutomaticProgress {
    /// The `ItemId` the check-in named.
    item_id: Uuid,
    /// The `PlaySessionId` the check-in named, whose transcode each automated
    /// progress keeps alive.
    play_session_id: Option<String>,
    /// When the position next advances.
    due: tokio::time::Instant,
}

impl SessionInfo {
    /// Records what a start or progress report says is playing (C#
    /// `SessionManager.UpdateNowPlayingItem`, which both `OnPlaybackStart` and
    /// `OnPlaybackProgress` call). A session recreated mid-playback gets its
    /// now-playing item back from the first progress report, since clients
    /// never resend the start. `now_playing` is what the report shows
    /// ([`NowPlayingItem::of`]): `None` when it carried no `Item` and the
    /// library does not have the item it names (C# leaves `NowPlayingItem`
    /// null then).
    /// The report's play state replaces the session's whole `PlayState`, as
    /// upstream copies each member, so a report without a live stream clears
    /// it; a report without a media source gets the item's own id (C#
    /// `info.MediaSourceId = info.ItemId.ToString("N")`).
    fn update_now_playing(
        &mut self,
        now_playing: Option<Arc<NowPlayingItem>>,
        info: &PlaybackProgressInfo,
        update_check_in: bool,
    ) {
        let now = Utc::now();
        self.now_playing_item_id = now_playing.as_ref().map(|item| item.item_id());
        self.now_playing_item = now_playing;
        self.last_activity_date = now;
        if update_check_in {
            self.last_playback_check_in = now;
            self.last_playback_check_in_position_ticks = info.position_ticks;
            self.automatic_progress = (!info.is_paused).then(|| AutomaticProgress {
                item_id: info.item_id,
                play_session_id: info.play_session_id.clone(),
                due: tokio::time::Instant::now() + AUTOMATIC_PROGRESS_PERIOD,
            });
        }
        // The date the pause began: kept across paused reports.
        if !info.is_paused {
            self.last_paused_date = None;
        } else if self.last_paused_date.is_none() {
            self.last_paused_date = Some(now);
        }
        let media_source_id = info
            .media_source_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| info.item_id.simple().to_string());
        self.play_state = PlayerStateInfo {
            position_ticks: info.position_ticks,
            can_seek: info.can_seek,
            is_paused: info.is_paused,
            is_muted: info.is_muted,
            volume_level: info.volume_level,
            audio_stream_index: info.audio_stream_index,
            subtitle_stream_index: info.subtitle_stream_index,
            media_source_id: Some(media_source_id),
            play_method: Some(info.play_method),
            repeat_mode: info.repeat_mode,
            playback_order: info.playback_order,
            live_stream_id: info.live_stream_id.clone(),
        };
        self.playlist_item_id.clone_from(&info.playlist_item_id);
    }

    /// Advances the position by a second (C# `ProgressIncrement`) when that is
    /// due at `now` (C# `OnProgressTimerCallback`, and what its automated
    /// `OnPlaybackProgress` changes on the session), and says whether it did.
    /// No position, or a negative one, counts as 0, and the position never
    /// reaches the item's runtime. A session that plays no item ends its
    /// automatic progress here: neither the idle stop nor the idle-session
    /// sweep would.
    fn advance_position(&mut self, now: tokio::time::Instant) -> bool {
        if self.now_playing_item.is_none() {
            self.automatic_progress = None;
        }
        let Some(progress) = self.automatic_progress.as_mut().filter(|p| p.due <= now) else {
            return false;
        };
        progress.due = now + AUTOMATIC_PROGRESS_PERIOD;
        let position = self
            .play_state
            .position_ticks
            .unwrap_or(0)
            .max(0)
            .saturating_add(TICKS_PER_SECOND);
        let runtime = self
            .now_playing_item
            .as_ref()
            .and_then(|item| item.run_time_ticks());
        if runtime.is_some_and(|runtime| position >= runtime) {
            return false;
        }
        self.play_state.position_ticks = Some(position);
        self.last_activity_date = Utc::now();
        true
    }

    /// Whether the session references `user_id` as its primary or an additional
    /// user (C# `SessionInfo.ContainsUser`).
    fn contains_user(&self, user_id: Uuid) -> bool {
        self.user_id == user_id || self.additional_users.iter().any(|u| u.user_id == user_id)
    }
}

/// What a playback report reads from its session: whose user data it saves,
/// how its log line and event name the session, and the item it already
/// plays. Copied out by [`FerrofinSessionManager::playback_session`] in place
/// of a clone of the whole [`SessionInfo`] (capabilities with any device
/// profile, and transcoding info), which a client reporting progress every
/// few seconds would pay on each report.
struct PlaybackSession {
    id: String,
    user_id: Uuid,
    /// The session's additional users (C# `AdditionalUsers`), by id.
    additional_user_ids: Vec<Uuid>,
    user_name: Option<String>,
    client: Option<String>,
    device_id: String,
    device_name: Option<String>,
    application_version: Option<String>,
    /// The item the session shows as playing, shared with the session.
    now_playing_item: Option<Arc<NowPlayingItem>>,
}

impl PlaybackSession {
    /// The item the session already shows, when a report naming the library
    /// item it shows names it again: C# `UpdateNowPlayingItem` keeps it
    /// (`info.Item = current`) and builds nothing. One whose build failed is
    /// not kept: the report replaces it, so the next listing builds the item
    /// again, as upstream's next report does. Kept only when the report that
    /// named it named `item_id` too, so its row is that id's library item
    /// (`libraryItem is not null`), and the item it shows has that id
    /// (`current.Id == info.ItemId`); never for a nil id.
    fn kept_now_playing_item(&self, item_id: Uuid) -> Option<Arc<NowPlayingItem>> {
        self.now_playing_item
            .as_ref()
            .filter(|item| {
                !item_id.is_nil()
                    && item.report.item_id == item_id
                    && item.item_id() == item_id
                    && item.row.is_some()
                    && !item.failed()
            })
            .cloned()
    }

    /// The `Item` an earlier report carried that the session shows, when its
    /// `Id` is `item_id` (C# `current.Id == info.ItemId`), though that report
    /// named another `ItemId`: kept as the item shown while the library has
    /// `item_id` (`info.Item = current`).
    fn shown_reported_item(&self, item_id: Uuid) -> Option<Arc<BaseItemDto>> {
        self.now_playing_item
            .as_deref()
            .filter(|item| item.item_id() == item_id)
            .and_then(|item| item.reported.clone())
    }

    /// What a stop names, C# `OnPlaybackStopped`'s `info.Item`: the stop's own
    /// `Item`, as sent; else, while the library has the item (`row`, the row
    /// the stop read), the one the session shows when the stop names it
    /// (`info.Item = current`), else `row`. Returned as its name and the
    /// event's `MediaInfo`, both `None` with no such item, beside the event's
    /// `Item` (C# `libraryItem`): the session's row when it shows the item,
    /// else `row`.
    fn stopped_item(
        &self,
        info: &PlaybackStopInfo,
        row: Option<&BaseItemEntity>,
    ) -> (
        Option<String>,
        Option<serde_json::Value>,
        Option<serde_json::Value>,
    ) {
        let kept = row.and_then(|_| self.kept_now_playing_item(info.item_id));
        let shown = row.and_then(|_| self.shown_reported_item(info.item_id));
        let library_row = kept.as_deref().and_then(|item| item.row.as_ref()).or(row);
        let (name, media_info) = match (&info.item, kept.as_deref(), shown.as_deref()) {
            (Some(item), _, _) | (None, None, Some(item)) => {
                (item.name.clone(), Some(reported_media_info(item)))
            }
            (None, Some(kept), _) => (kept.name().map(str::to_owned), kept.media_info()),
            (None, None, None) => (
                library_row.and_then(|row| row.name.clone()),
                library_row.map(playback_media_info),
            ),
        };
        (name, media_info, library_row.map(playback_library_item))
    }

    /// The library row the session holds for the item `item_id` names (C#
    /// `GetNowPlayingItem`'s `FullNowPlayingItem`), read by the report that
    /// named it, so the next report naming it reads it no more.
    fn library_row(&self, item_id: Uuid) -> Option<&BaseItemEntity> {
        self.now_playing_item
            .as_deref()
            .filter(|item| item.report.item_id == item_id)
            .and_then(|item| item.row.as_ref())
    }

    fn of(session: &SessionInfo) -> Self {
        Self {
            id: session.id.clone(),
            user_id: session.user_id,
            additional_user_ids: session.additional_users.iter().map(|u| u.user_id).collect(),
            user_name: session.user_name.clone(),
            client: session.client.clone(),
            device_id: session.device_id.clone(),
            device_name: session.device_name.clone(),
            application_version: session.application_version.clone(),
            now_playing_item: session.now_playing_item.clone(),
        }
    }
}

/// How long a playing session may go without a client check-in before it is
/// stopped, and how often that is checked (`CheckForIdlePlayback`'s timer and
/// `TotalMinutes > 5`).
const IDLE_PLAYBACK_MINUTES: u64 = 5;

/// How often a playing session's position advances by a second between
/// check-ins (C# `SessionInfo`'s one-second timer).
const AUTOMATIC_PROGRESS_PERIOD: std::time::Duration = std::time::Duration::from_secs(1);

/// How often the playback checks run: upstream's inactive-session timer
/// period, one minute.
const PLAYBACK_CHECK_PERIOD: std::time::Duration = std::time::Duration::from_mins(1);

/// Whether the idle check runs on the `minute`-th tick of the one-minute
/// loop: every [`IDLE_PLAYBACK_MINUTES`]th.
fn idle_check_due(minute: u64) -> bool {
    minute.is_multiple_of(IDLE_PLAYBACK_MINUTES)
}

/// The server → client message envelope pushed over a WebSocket.
///
/// The C# `WebSocketMessage<T>` carries `{ MessageType, MessageId, Data }`; the
/// object-safe trait already reduced `Data` to a pre-serialized JSON string, so
/// this envelope embeds it verbatim as a raw JSON value.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct OutboundMessage<'a> {
    message_type: SessionMessageType,
    message_id: String,
    /// The already-serialized payload, embedded as raw JSON.
    data: serde_json::Value,
    #[serde(skip)]
    _marker: std::marker::PhantomData<&'a ()>,
}

/// The concrete session manager.
///
/// Holds injected siblings and the in-memory session table. The table is an
/// async [`Mutex`] so the managers' `async fn`s can take it without blocking a
/// runtime worker; it is **never** held while a push is delivered —
/// `FerrofinSessionManager::broadcast` snapshots its targets and releases the
/// guard before handing the message to the bus.
#[derive(Clone)]
pub struct FerrofinSessionManager {
    user_manager: Arc<dyn UserManager>,
    device_manager: Arc<dyn DeviceManager>,
    user_data_manager: Arc<dyn UserDataManager>,
    library_manager: Arc<dyn LibraryManager>,
    /// Injected DTO-assembly seam: builds each playing session's
    /// `NowPlayingItem` ([`Self::get_item_info`]).
    dto_service: Arc<dyn DtoService>,
    event_manager: Arc<dyn EventManager>,
    /// The database handle, used for the permission checks the injected traits
    /// do not surface (the same escape hatch `FerrofinDtoService` uses). Reads
    /// only the `Permissions` table via [`has_permission`].
    db: Database,
    /// This server's stable id, stamped onto each session (C# `SystemId`).
    server_id: String,
    /// The pool of active sessions keyed by session key (`app + deviceId +
    /// userId`) ignoring case, matching the C# `_activeConnections` keying
    /// (`StringComparer.OrdinalIgnoreCase`).
    sessions: Arc<Mutex<HashMap<String, SessionInfo>>>,
    /// Which sessions are still holding each open live stream, keyed by the
    /// [`stream_key`] of its `LiveStreamId` (upstream's dictionary is
    /// `OrdinalIgnoreCase`); the inner map pairs each session id with its
    /// play-session id and back again.
    ///
    /// Port of `SessionManager._activeLiveStreamSessions`. It exists because a
    /// live stream's consumer count is real and shared: a Live TV channel two
    /// people are watching is ONE stream with two consumers, so a duplicate
    /// `PlaybackStopped` must not decrement twice and tear the tuner down under
    /// the other viewer. (An explicit `POST /LiveStreams/Close` bypasses this
    /// map and decrements directly, exactly as upstream's
    /// `MediaInfoController.CloseLiveStream` does.)
    ///
    /// The pairing is what makes that work: one viewer is known by two ids (the
    /// session and the play session), and a release under either drops BOTH, so
    /// it counts once. A plain set of released ids would count that viewer
    /// twice and close a stream another viewer is still watching.
    ///
    /// Entries come only from start and progress reports that name the
    /// `LiveStreamId` of a stream the server has open, and go with the release
    /// that closes it, else within a minute of another close
    /// ([`Self::forget_closed_live_streams`]). Upstream registers any
    /// id a report names, so one signed-in client can grow its map until a
    /// restart (owner decision, gl-1490, 2026-12-23).
    ///
    /// The guard lasts only while a stream has an entry. A stream with no entry
    /// (no report named it while open, or its last holder released) is closed
    /// by any release, as upstream has done since 12.0-rc2: that is what frees
    /// the tuner of a client whose reports omit the `LiveStreamId`. So a
    /// release after the last holder's closes again, which costs nothing unless
    /// an unregistered viewer shares the stream.
    active_live_stream_sessions: Arc<Mutex<HashMap<String, HashMap<String, String>>>>,
    /// The live socket tokens this process has opened per session, so a close
    /// only releases a socket this process actually counted, and a close from
    /// a previous session instance cannot touch a recreated row.
    local_sockets: Arc<Mutex<HashMap<String, std::collections::HashSet<u64>>>>,
    /// Serializes the `MaxActiveSessions` admission decision with the session
    /// creation that satisfies it.
    ///
    /// The count is read from [`Self::sessions`] but the session that makes the
    /// count go up is only inserted several `await`s later (token mint, device
    /// row, `upsert_session`). Without this gate every login in a concurrent
    /// burst observes the *pre-burst* count and is admitted, so a user capped at
    /// one session ends up with as many as the burst was wide — measured live at
    /// 23 of 24. Taken **only** when the user actually has a limit, so the
    /// default (`0` = unlimited, what every user has unless an admin says
    /// otherwise) still logs in with no added serialization.
    session_limit_gate: Arc<Mutex<()>>,
    /// This process's id in `FerrofinSessions.OwnerInstanceId`.
    instance_id: String,
    /// The idle-session window in milliseconds, stamped on `ExpiresAtMs` by
    /// each request. Set by `run_playback_checks` from the server settings.
    idle_session_window_ms: Arc<std::sync::atomic::AtomicI64>,
    /// When session activity last stamped each user's `LastActivityDate`
    /// ([`Self::stamp_user_activity`]). The user a request carries can be the
    /// auth cache's copy, read before that stamp.
    user_activity: Arc<std::sync::Mutex<HashMap<Uuid, DateTime<Utc>>>>,
    /// The session message bus the HTTP WebSocket handler registers client
    /// sinks on. A bus-registered socket counts as a live controller (it drives
    /// `SupportsRemoteControl`) and is the delivery path for every push.
    bus: Option<Arc<dyn SessionMessageBus>>,
    /// The media-source manager, when wired — the owner of the open-live-stream
    /// table. `OnPlaybackStopped` closes the reported live stream through it
    /// (C# `CloseLiveStreamIfNeededAsync`); without it that close is a no-op and
    /// an abandoned live stream stays open until the client asks explicitly.
    /// It also resolves the media source a session's reports name, whose
    /// streams and runtime the `NowPlayingItem` shows
    /// ([`Self::now_playing_item`]); without it the item shows neither.
    media_sources: Option<Arc<dyn MediaSourceManager>>,
    /// The music manager, when wired — used only by `SendPlayCommand`'s
    /// `PlayInstantMix` translation (C# `TranslateItemForInstantMix`). Without
    /// it a cast instant-mix falls back to playing the seed item itself.
    music_manager: Option<Arc<dyn MusicManager>>,
    /// The server configuration, when wired — read for
    /// `DisplaySpecialsWithinSeasons` when a cast continues into a series
    /// (`SendPlayCommand`'s `Series.GetEpisodes`). Without it that setting
    /// takes its stock default.
    config: Option<Arc<dyn ServerConfigurationManager>>,
    /// Wakes [`Self::run_automatic_progress`] when a check-in moved the time a
    /// session's position next advances.
    automatic_progress_restarted: Arc<tokio::sync::Notify>,
    /// The C# `event` fields `SessionInfoWebSocketListener` subscribes to, as
    /// one broadcast ([`SessionManager::subscribe_session_events`]). Raised by
    /// [`Self::raise`] after each state change, outside the sessions lock.
    session_events: tokio::sync::broadcast::Sender<SessionEvent>,
    /// Set by [`SessionManager::begin_draining`]: no new session is admitted
    /// while the HA drain finishes. Existing sessions are untouched.
    draining: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for FerrofinSessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinSessionManager")
            .field("server_id", &self.server_id)
            .finish_non_exhaustive()
    }
}

impl FerrofinSessionManager {
    /// Creates a session manager over the injected siblings.
    ///
    /// `server_id` is this server's stable id (the composition root's
    /// `SystemId`); it is stamped onto every session and the
    /// `AuthenticationResult`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        user_manager: Arc<dyn UserManager>,
        device_manager: Arc<dyn DeviceManager>,
        user_data_manager: Arc<dyn UserDataManager>,
        library_manager: Arc<dyn LibraryManager>,
        dto_service: Arc<dyn DtoService>,
        event_manager: Arc<dyn EventManager>,
        db: Database,
        server_id: impl Into<String>,
    ) -> Self {
        Self {
            user_manager,
            device_manager,
            user_data_manager,
            library_manager,
            dto_service,
            event_manager,
            db,
            server_id: server_id.into(),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_live_stream_sessions: Arc::new(Mutex::new(HashMap::new())),
            session_limit_gate: Arc::new(Mutex::new(())),
            local_sockets: Arc::new(Mutex::new(HashMap::new())),
            instance_id: Uuid::new_v4().to_string(),
            idle_session_window_ms: Arc::new(std::sync::atomic::AtomicI64::new(
                DEFAULT_IDLE_SESSION_WINDOW_MS,
            )),
            user_activity: Arc::new(std::sync::Mutex::new(HashMap::new())),
            media_sources: None,
            music_manager: None,
            config: None,
            bus: None,
            automatic_progress_restarted: Arc::new(tokio::sync::Notify::new()),
            session_events: tokio::sync::broadcast::channel(SESSION_EVENT_CAPACITY).0,
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Raises `event` to the `Sessions` stream subscribers. Called after the
    /// change it reports and outside the sessions lock, so a snapshot built on
    /// receipt shows it. Nobody subscribed is not an error.
    fn raise(&self, event: SessionEvent) {
        let _ = self.session_events.send(event);
    }

    /// Whether the session pool is the database's (PostgreSQL) rather than
    /// this process's. SQLite keeps the single-process behaviour (design
    /// invariant I7), so its pool is the in-memory map only.
    fn durable_sessions(&self) -> bool {
        cluster_sessions::durable_sessions(&self.db)
    }

    /// Runs `f` over the session pool. On PostgreSQL the pool is refreshed
    /// from `FerrofinSessions` first, so what `f` sees is a row another pod
    /// wrote, or one a previous process left, not this process's stale copy.
    /// A database failure is returned, never hidden behind the local pool.
    async fn with_sessions<R>(
        &self,
        f: impl FnOnce(&mut HashMap<String, SessionInfo>) -> R,
    ) -> Result<R, ServiceError> {
        let mut sessions = self.sessions.lock().await;
        if !self.durable_sessions() {
            return Ok(f(&mut sessions));
        }
        let mut connection = self.db.pool().acquire().await.map_err(db_err)?;
        Self::refresh_sessions(&mut connection, &mut sessions).await?;
        Ok(f(&mut sessions))
    }

    /// Runs `f` over the session pool in one database transaction on
    /// PostgreSQL, writing the changed rows back before the commit. `user`
    /// takes the admission advisory lock first, so a count inside `f` and the
    /// insert it admits are one decision across pods (HA-01). Any database
    /// failure is returned and the local pool is restored to its committed
    /// state; a failed read or write never becomes a successful request.
    async fn with_sessions_mut<R>(
        &self,
        user: Option<Uuid>,
        f: impl FnOnce(&mut HashMap<String, SessionInfo>) -> R,
    ) -> Result<R, ServiceError> {
        let mut sessions = self.sessions.lock().await;
        if !self.durable_sessions() {
            return Ok(f(&mut sessions));
        }
        let mut transaction = self.db.begin_row_write().await?;
        if let Some(user) = user {
            let stored = guid_to_db(user);
            cluster_sessions::lock_admission(&mut transaction, &stored).await?;
        }
        let loaded = Self::refresh_sessions(&mut transaction, &mut sessions).await?;
        let db_now = cluster_sessions::database_now_ms(&mut transaction).await?;
        let snapshot = sessions.clone();
        let result = f(&mut sessions);
        let emptied =
            match Self::write_sessions(&mut transaction, &mut sessions, &loaded, db_now).await {
                Ok(emptied) => emptied,
                Err(error) => {
                    let _ = transaction.rollback().await;
                    *sessions = snapshot;
                    return Err(error.into());
                }
            };
        if let Err(error) = transaction.commit().await {
            *sessions = snapshot;
            return Err(db_err(error));
        }
        drop(sessions);
        if !emptied.is_empty() {
            self.close_emptied_live_streams(emptied).await;
        }
        Ok(result)
    }

    /// Loads the live rows into the pool and returns them by id: the version
    /// each write must still find.
    async fn refresh_sessions(
        conn: &mut ferrofin_db::sql::Conn<'_>,
        sessions: &mut HashMap<String, SessionInfo>,
    ) -> Result<HashMap<String, SessionRecord>, ferrofin_db::DbError> {
        let rows = cluster_sessions::live(conn).await?;
        let mut loaded = HashMap::new();
        let mut live = std::collections::HashSet::new();
        for record in rows {
            live.insert(record.id.clone());
            if sessions
                .get(&record.session_key)
                .is_some_and(|session| session.id == record.id)
            {
                sessions
                    .get_mut(&record.session_key)
                    .expect("checked above")
                    .merge_record(&record);
            } else {
                sessions.insert(
                    record.session_key.clone(),
                    SessionInfo::from_record(&record),
                );
            }
            loaded.insert(record.id.clone(), record);
        }
        // A row that ended elsewhere (or expired) leaves the pool.
        sessions.retain(|_, session| live.contains(&session.id));
        Ok(loaded)
    }

    /// Writes the pool's changed sessions and deletes the rows it no longer
    /// holds, sorted by id so two pods updating the same rows take their locks
    /// in the same order. Unchanged rows cost nothing. Returns the live-stream
    /// ids that lost their last viewer.
    async fn write_sessions(
        conn: &mut ferrofin_db::sql::Conn<'_>,
        sessions: &mut HashMap<String, SessionInfo>,
        loaded: &HashMap<String, SessionRecord>,
        db_now: i64,
    ) -> Result<Vec<String>, ferrofin_db::DbError> {
        const MAX_CONFLICTS: usize = 4;
        let mut live = std::collections::HashSet::new();
        let mut keys: Vec<String> = sessions.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let Some(session) = sessions.get_mut(&key) else {
                continue;
            };
            let mut record = session.to_record(&key);
            normalize_record_times(
                &mut record,
                loaded.get(&session.id),
                session.pending_idle_window_ms,
                db_now,
            );
            match loaded.get(&session.id) {
                None => {
                    let stored = cluster_sessions::upsert(conn, &record).await?;
                    session.apply_stored(&stored);
                }
                Some(old) if *old == record => {
                    session.pending_idle_window_ms = None;
                }
                Some(old) => {
                    let base = old.clone();
                    let original = record;
                    let mut attempt = original.clone();
                    let mut expected = old.row_version;
                    let mut stored = None;
                    for _ in 0..MAX_CONFLICTS {
                        if let Some(updated) =
                            cluster_sessions::update(conn, &attempt, expected).await?
                        {
                            stored = Some(updated);
                            break;
                        }
                        let Some(current) = cluster_sessions::by_id_any(conn, &session.id).await?
                        else {
                            return Err(ferrofin_db::DbError::SessionConflict {
                                id: session.id.clone(),
                            });
                        };
                        attempt = cluster_sessions::merge_change(&base, &original, &current);
                        expected = current.row_version;
                    }
                    let stored = stored.ok_or_else(|| ferrofin_db::DbError::SessionConflict {
                        id: session.id.clone(),
                    })?;
                    session.apply_stored(&stored);
                }
            }
            live.insert(session.id.clone());
        }
        let mut deleted: Vec<String> = loaded
            .keys()
            .filter(|id| !live.contains(*id))
            .cloned()
            .collect();
        deleted.sort();
        let mut emptied = Vec::new();
        for id in deleted {
            cluster_sessions::delete(conn, &id).await?;
            let mut streams =
                cluster_sessions::release_session_from_live_streams(conn, &id).await?;
            emptied.append(&mut streams);
        }
        emptied.sort();
        emptied.dedup();
        Ok(emptied)
    }

    /// Closes each live stream whose last viewer row was removed, and drops its
    /// local holder entry. Only a stream currently open on this pod is closed
    /// here; the tuner's fate is still the media-source manager's.
    async fn close_emptied_live_streams(&self, emptied: Vec<String>) {
        for stream_id in emptied {
            let key = stream_key(&stream_id);
            self.active_live_stream_sessions.lock().await.remove(&key);
            if let Some(sources) = &self.media_sources
                && self.live_stream_is_open(&stream_id).await
                && let Err(err) = sources.close_live_stream(&stream_id).await
            {
                error!(%stream_id, %err, "error closing a live stream whose last viewer left");
            }
        }
    }

    /// Attaches the session message bus, so sessions whose WebSocket registered
    /// a sink there count as live (remote-controllable) and receive pushes.
    #[must_use]
    pub fn with_session_bus(mut self, bus: Arc<dyn SessionMessageBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Wires the media-source manager (composition root only), so a
    /// playback-stopped report closes the live stream it names — the C#
    /// `OnPlaybackStopped` -> `CloseLiveStreamIfNeededAsync` path. Without it
    /// live streams are only ever closed by an explicit `/LiveStreams/Close`,
    /// and a session's `NowPlayingItem` carries no `MediaStreams` and the
    /// item's own runtime.
    #[must_use]
    pub fn with_media_sources(mut self, media_sources: Arc<dyn MediaSourceManager>) -> Self {
        self.media_sources = Some(media_sources);
        self
    }

    /// Wires the music manager (composition root only), so casting an instant
    /// mix to a device expands the seed item into the mix — the C#
    /// `SendPlayCommand` -> `TranslateItemForInstantMix` path. Without it a
    /// `PlayInstantMix` cast degrades to playing the seed item alone.
    #[must_use]
    pub fn with_music_manager(mut self, music_manager: Arc<dyn MusicManager>) -> Self {
        self.music_manager = Some(music_manager);
        self
    }

    /// Wires the server configuration (composition root only), so a cast that
    /// continues into a series reads `DisplaySpecialsWithinSeasons` live, as
    /// `Series.GetSeasonEpisodes` does. Without it the stock default applies.
    #[must_use]
    pub fn with_configuration(mut self, config: Arc<dyn ServerConfigurationManager>) -> Self {
        self.config = Some(config);
        self
    }

    /// Whether the session has a live controller (C#
    /// `ISessionController.IsSessionActive`): a sink registered on the bus.
    fn has_live_controller(&self, session: &SessionInfo) -> bool {
        self.bus
            .as_ref()
            .is_some_and(|bus| bus.is_connected(&session.id))
    }

    /// Bus-aware `SupportsRemoteControl` (C# `SessionInfo.SupportsRemoteControl`).
    fn session_supports_remote_control(&self, session: &SessionInfo) -> bool {
        session.capabilities.supports_media_control && self.has_live_controller(session)
    }

    /// Maps a session to its wire DTO with the liveness fields computed against
    /// the bus: the DTO every read returns and every session event carries.
    ///
    /// `IsActive` is always true: C# `SessionInfo.IsActive` is true for a
    /// session with no controller (one that never opened a socket) and for one
    /// with a live socket, and a session whose last socket closes is ended
    /// (`CloseIfNeededAsync`), so it is never listed with a dead controller.
    fn to_dto(&self, session: &SessionInfo) -> SessionInfoDto {
        let mut dto = session_info_to_dto(session);
        dto.is_active = true;
        dto.supports_remote_control = self.session_supports_remote_control(session);
        dto
    }

    /// The JSON payload of a session-lifecycle event: the session's
    /// [`Self::to_dto`], except that a session ended because its last socket
    /// closed is not active. C# raises that `SessionEnded` from
    /// `CloseIfNeededAsync` while the dead controller is still attached, so
    /// `IsActive` is false there (`SessionInfo.cs:210-229`); a logout
    /// (`ReportSessionEnded`) publishes before the controllers are disposed.
    fn event_payload(&self, session: &SessionInfo, socket_closed: bool) -> String {
        let mut dto = self.to_dto(session);
        dto.is_active = !socket_closed;
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Removes the session from the pool, closes its sockets and raises
    /// `SessionEnded` (C# `ReportSessionEnded`, and the end of
    /// `CloseIfNeededAsync` when `socket_closed`; both end in `OnSessionEnded`,
    /// which disposes the session). An unknown id is a no-op.
    async fn end_session(&self, session_id: &str, socket_closed: bool) -> Result<(), ServiceError> {
        let removed = self
            .with_sessions_mut(None, |sessions| {
                let key = sessions
                    .iter()
                    .find(|(_, s)| s.id == session_id)
                    .map(|(k, _)| k.clone());
                key.and_then(|k| sessions.remove(&k))
            })
            .await?;
        if let Some(session) = removed {
            self.local_sockets.lock().await.remove(session_id);
            let payload = self.event_payload(&session, socket_closed);
            // Before the event, whose consumers are awaited: a revoked token's
            // socket must not stay open for as long as they take.
            if let Some(bus) = &self.bus {
                bus.disconnect(session_id);
            }
            let _ = self.event_manager.publish("SessionEnded", &payload).await;
            self.raise(SessionEvent::SessionEnded);
        }
        Ok(())
    }

    /// Port of `SessionManager.CheckForIdlePlayback`: every session playing
    /// something that has not checked in for more than
    /// `IDLE_PLAYBACK_MINUTES` at `now` is stopped, at the position its
    /// client last reported (upstream PR #17631) and with its media source.
    /// As upstream, the stop names no live stream, so it releases none. Its
    /// stop event gets the dashboard's "has finished playing" entry from the
    /// `PlaybackStopLogger` port (`crate::playback_activity`), as a client's
    /// own stop does.
    pub async fn check_for_idle_playback(&self, now: DateTime<Utc>) {
        let window = chrono::Duration::minutes(IDLE_PLAYBACK_MINUTES.cast_signed());
        let idle: Vec<(String, PlaybackStopInfo)> = match self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .filter(|s| {
                        s.now_playing_item_id.is_some() && now - s.last_playback_check_in > window
                    })
                    .map(|s| {
                        let stop = PlaybackStopInfo {
                            // C# `Item = session.NowPlayingItem`: a reported `Item`
                            // as sent; the stop keeps a library one itself.
                            item: s
                                .now_playing_item
                                .as_ref()
                                .and_then(|item| item.reported.as_deref().cloned()),
                            item_id: s.now_playing_item_id.unwrap_or_default(),
                            session_id: Some(s.id.clone()),
                            media_source_id: s.play_state.media_source_id.clone(),
                            position_ticks: s.last_playback_check_in_position_ticks,
                            ..PlaybackStopInfo::default()
                        };
                        (s.id.clone(), stop)
                    })
                    .collect()
            })
            .await
        {
            Ok(idle) => idle,
            Err(err) => {
                warn!(%err, "cannot read sessions for the idle playback check");
                return;
            }
        };
        for (session_id, stop) in idle {
            debug!(session_id, "session has gone idle while playing");
            if let Err(err) = self.on_playback_stopped(&stop).await {
                debug!(session_id, %err, "error stopping idle playback");
            }
        }
    }

    /// Port of `SessionManager.CheckForInactiveSteams`: every session paused
    /// on something for more than `threshold_minutes` at `now` is sent a
    /// `Stop` at its position, as from itself.
    pub async fn check_for_inactive_streams(&self, threshold_minutes: i32, now: DateTime<Utc>) {
        let inactive: Vec<(String, Uuid, Option<i64>)> = match self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .filter(|s| {
                        s.now_playing_item_id.is_some()
                            && s.play_state.is_paused
                            && s.last_paused_date.is_some_and(|paused| {
                                now - paused
                                    > chrono::Duration::minutes(i64::from(threshold_minutes))
                            })
                    })
                    .map(|s| (s.id.clone(), s.user_id, s.play_state.position_ticks))
                    .collect()
            })
            .await
        {
            Ok(inactive) => inactive,
            Err(err) => {
                warn!(%err, "cannot read sessions for the inactive-session check");
                return;
            }
        };
        for (session_id, user_id, position_ticks) in inactive {
            debug!(
                session_id,
                threshold_minutes, "session has been inactive; stopping it"
            );
            let stop = PlaystateRequest {
                command: PlaystateCommand::Stop,
                seek_position_ticks: position_ticks,
                controlling_user_id: Some(user_id.to_string()),
            };
            if let Err(err) = self
                .send_playstate_command(&session_id, &session_id, &stop)
                .await
            {
                debug!(session_id, %err, "error stopping inactive session");
            }
        }
    }

    /// Ends every session that has no live socket, plays nothing and made no
    /// request for longer than `window` before `now`, through the path a
    /// closed socket takes ([`SessionManager::close_if_needed`]: `SessionEnded`
    /// and its activity-log entry). The device's capabilities are kept, so a
    /// returning client's new session inherits them. Ferrofin only: upstream
    /// never ends a socketless session (see the module docs).
    pub async fn evict_idle_sessions(&self, window: chrono::TimeDelta, now: DateTime<Utc>) {
        let is_idle = |s: &SessionInfo| {
            s.now_playing_item_id.is_none()
                && now - s.last_activity_date > window
                && !self.has_live_controller(s)
        };
        let candidates: Vec<String> = match self
            .with_sessions(|sessions| {
                sessions
                    .iter()
                    .filter(|(_, s)| is_idle(s))
                    .map(|(key, _)| key.clone())
                    .collect()
            })
            .await
        {
            Ok(candidates) => candidates,
            Err(err) => {
                warn!(%err, "cannot read sessions for the idle-session sweep");
                return;
            }
        };
        for key in candidates {
            // Checked again just before it ends, since ending each earlier
            // one awaits its `SessionEnded` consumers: a request or a socket
            // since the snapshot keeps the session. This narrows the race
            // with a returning client to the close itself, which only makes
            // it reconnect or its next request start the session again.
            let Some(session_id) = (match self
                .with_sessions(|sessions| {
                    sessions
                        .get(&key)
                        .filter(|s| is_idle(s))
                        .map(|s| s.id.clone())
                })
                .await
            {
                Ok(session_id) => session_id,
                Err(err) => {
                    warn!(%err, "cannot re-read a session before ending it");
                    continue;
                }
            }) else {
                continue;
            };
            debug!(session_id, "ending an idle session with no socket");
            if let Err(err) = self.close_if_needed(&session_id).await {
                warn!(session_id, %err, "error ending an idle session");
            }
        }
    }

    /// Runs [`Self::check_for_idle_playback`],
    /// [`Self::check_for_inactive_streams`] and [`Self::evict_idle_sessions`]
    /// for as long as the host lives: the port of
    /// `SessionManager.StartCheckTimers`' two timers, plus the idle-session
    /// sweep and `forget_closed_live_streams`, which upstream does not have.
    /// Every minute the inactive check runs while `InactiveSessionThreshold`
    /// (read live) is above 0, sessions idle past `idle_session_window` end
    /// and closed live streams lose their holders, and every
    /// `IDLE_PLAYBACK_MINUTES` minutes the idle check runs. Upstream starts
    /// its timers with a playback and stops them while nothing plays; here
    /// they then find nothing to do. The composition root spawns this and
    /// aborts it when the host is torn down.
    pub async fn run_playback_checks(
        self: Arc<Self>,
        config: Arc<dyn ServerConfigurationManager>,
        idle_session_window: std::time::Duration,
    ) {
        let idle_session_window =
            chrono::TimeDelta::from_std(idle_session_window).unwrap_or(chrono::TimeDelta::MAX);
        self.idle_session_window_ms.store(
            idle_session_window.num_milliseconds(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut minutes = tokio::time::interval_at(
            tokio::time::Instant::now() + PLAYBACK_CHECK_PERIOD,
            PLAYBACK_CHECK_PERIOD,
        );
        minutes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut minute: u64 = 0;
        loop {
            minutes.tick().await;
            minute += 1;
            let threshold = match config.configuration().await {
                Ok(configuration) => configuration.inactive_session_threshold,
                Err(err) => {
                    debug!(%err, "configuration unavailable; skipping the inactive-session check");
                    0
                }
            };
            self.run_playback_checks_at(minute, threshold, idle_session_window, Utc::now())
                .await;
        }
    }

    /// One tick of [`Self::run_playback_checks`]: the `minute`-th, with the
    /// `InactiveSessionThreshold` and idle-session window in force, at `now`.
    async fn run_playback_checks_at(
        &self,
        minute: u64,
        threshold: i32,
        idle_session_window: chrono::TimeDelta,
        now: DateTime<Utc>,
    ) {
        if threshold > 0 {
            self.check_for_inactive_streams(threshold, now).await;
        }
        if idle_check_due(minute) {
            self.check_for_idle_playback(now).await;
        }
        self.evict_idle_sessions(idle_session_window, now).await;
        // The rows' own deadlines, on the database clock: expired sessions go,
        // and a pod that died leaves its ownership behind but not its session.
        self.sweep_sessions().await;
        self.forget_closed_live_streams().await;
    }

    /// Deletes the session rows whose idle window passed, releases their
    /// live-stream pairings, and clears the owners whose heartbeat lapsed
    /// (HA-01). One bounded batch per call; the one-minute loop calls it, and
    /// a test calls it after injecting an expiry. `SessionEnded` is raised on
    /// this pod from the expired row itself; broadcasting it to the other pods
    /// over the session bus is Phase 3 work.
    pub async fn sweep_sessions(&self) {
        if !self.durable_sessions() {
            return;
        }
        let (expired, emptied) = {
            let Ok(mut transaction) = self.db.begin_row_write().await else {
                return;
            };
            let expired = match cluster_sessions::expire_sessions(&mut transaction).await {
                Ok(expired) => expired,
                Err(err) => {
                    debug!(%err, "error sweeping expired sessions");
                    return;
                }
            };
            let mut emptied = Vec::new();
            for record in &expired {
                match cluster_sessions::release_session_from_live_streams(
                    &mut transaction,
                    &record.id,
                )
                .await
                {
                    Ok(mut streams) => emptied.append(&mut streams),
                    Err(err) => {
                        debug!(%err, session_id = %record.id, "error releasing a dead session's live streams");
                    }
                }
            }
            if let Err(err) = transaction.commit().await {
                error!(%err, "error committing the session sweep");
                return;
            }
            (expired, emptied)
        };
        for record in expired {
            self.local_sockets.lock().await.remove(&record.id);
            let removed = {
                let mut sessions = self.sessions.lock().await;
                let key = sessions
                    .iter()
                    .find(|(_, session)| session.id == record.id)
                    .map(|(key, _)| key.clone());
                key.and_then(|key| sessions.remove(&key))
            };
            let session = removed.unwrap_or_else(|| SessionInfo::from_record(&record));
            // The same end-of-session cleanup a closed socket runs, even when
            // this pod never had the expired session in its memory.
            let _ = self
                .event_manager
                .publish("SessionEnded", &self.event_payload(&session, true))
                .await;
            self.raise(SessionEvent::SessionEnded);
        }
        if !emptied.is_empty() {
            self.close_emptied_live_streams(emptied).await;
        }
        self.heartbeat_sessions_logged().await;
    }

    async fn heartbeat_sessions_logged(&self) {
        if let Err(err) = self.heartbeat_sessions().await {
            warn!(%err, "session ownership heartbeat failed");
        }
    }

    /// Refreshes ownership only of sessions this pod still holds live sockets
    /// for, clears lapsed owners (preserving their socket count), and claims
    /// rows whose owner is absent or lapsed. Runs from
    /// [`Self::run_session_heartbeat`] and the one-minute sweep.
    ///
    /// # Errors
    /// A database error.
    pub async fn heartbeat_sessions(&self) -> Result<(), ServiceError> {
        if !self.durable_sessions() {
            return Ok(());
        }
        let mut ids: Vec<String> = self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .filter(|session| self.has_live_controller(session))
                    .map(|session| session.id.clone())
                    .collect()
            })
            .await?;
        ids.sort();
        let instance_id = self.instance_id.clone();
        let mut transaction = self.db.begin_row_write().await?;
        for id in &ids {
            cluster_sessions::heartbeat_owner(&mut transaction, id, &instance_id, OWNER_TTL_MS)
                .await?;
        }
        cluster_sessions::expire_owners(&mut transaction).await?;
        for id in &ids {
            cluster_sessions::take_over_owner(&mut transaction, id, &instance_id, OWNER_TTL_MS)
                .await?;
        }
        transaction.commit().await.map_err(db_err)?;
        Ok(())
    }

    /// Runs [`Self::heartbeat_sessions`] every `every` until `shutdown`
    /// resolves. A transient database error is logged and retried.
    pub async fn run_session_heartbeat<F>(self: Arc<Self>, every: std::time::Duration, shutdown: F)
    where
        F: std::future::Future<Output = ()>,
    {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                _ = ticker.tick() => self.heartbeat_sessions_logged().await,
            }
        }
    }

    /// Registers one live socket on the session's row: claims ownership when
    /// unowned/lapsed and increments `SocketCount`. `token` is this
    /// connection's unique registration token; closing it later only releases
    /// a socket that was successfully opened.
    ///
    /// # Errors
    /// A database error.
    async fn record_socket_opened(&self, session_id: &str, token: u64) -> Result<(), ServiceError> {
        if !self.durable_sessions() {
            return Ok(());
        }
        {
            let mut sockets = self.local_sockets.lock().await;
            sockets
                .entry(session_id.to_owned())
                .or_default()
                .insert(token);
        }
        let result = async {
            let mut transaction = self.db.begin_row_write().await?;
            let instance_id = self.instance_id.clone();
            cluster_sessions::add_socket(&mut transaction, session_id, &instance_id, OWNER_TTL_MS)
                .await?;
            transaction.commit().await.map_err(db_err)?;
            Ok::<(), ServiceError>(())
        }
        .await;
        if result.is_err() {
            let mut sockets = self.local_sockets.lock().await;
            if let Some(set) = sockets.get_mut(session_id) {
                set.remove(&token);
                if set.is_empty() {
                    sockets.remove(session_id);
                }
            }
        }
        result
    }

    /// Releases one live socket from the session's row. A token this process
    /// never opened (or already released, or cleared when its session ended)
    /// is a no-op, so a stale close cannot affect a recreated session. The
    /// database update also carries the owning instance, and `last_local`
    /// clears ownership when this was the pod's last socket.
    ///
    /// # Errors
    /// A database error.
    async fn record_socket_closed(&self, session_id: &str, token: u64) -> Result<(), ServiceError> {
        if !self.durable_sessions() {
            return Ok(());
        }
        let last_local = {
            let mut sockets = self.local_sockets.lock().await;
            let Some(set) = sockets.get_mut(session_id) else {
                return Ok(());
            };
            if !set.remove(&token) {
                return Ok(());
            }
            let last = set.is_empty();
            if last {
                sockets.remove(session_id);
            }
            last
        };
        let mut transaction = self.db.begin_row_write().await?;
        let instance_id = self.instance_id.clone();
        cluster_sessions::release_socket(&mut transaction, session_id, &instance_id, last_local)
            .await?;
        transaction.commit().await.map_err(db_err)?;
        Ok(())
    }

    /// Advances the position of every playing session by a second each second
    /// its client does not report (C# `SessionInfo.StartAutomaticProgress`),
    /// until the caller aborts it. Asleep while no session plays. The
    /// composition root spawns this and aborts it when the host is torn down.
    pub async fn run_automatic_progress(self: Arc<Self>) {
        loop {
            let next = match self
                .with_sessions(|sessions| {
                    sessions
                        .values()
                        .filter_map(|s| s.automatic_progress.as_ref().map(|p| p.due))
                        .min()
                })
                .await
            {
                Ok(next) => next,
                Err(err) => {
                    warn!(%err, "cannot read sessions for automatic progress; retrying");
                    Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
                }
            };
            let due = async {
                match next {
                    Some(due) => tokio::time::sleep_until(due).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.automatic_progress_restarted.notified() => {}
                () = due => self.advance_positions(tokio::time::Instant::now()).await,
            }
        }
    }

    /// Advances every session whose automatic progress is due at `now` and
    /// announces each, as upstream's automated `OnPlaybackProgress` does: no
    /// check-in and no saved user data. The session changes under one lock, so
    /// a stop that arrives meanwhile is not undone, which upstream's timer can
    /// do.
    async fn advance_positions(&self, now: tokio::time::Instant) {
        let payloads: Vec<String> = match self
            .with_sessions_mut(None, |sessions| {
                let mut payloads = Vec::new();
                let mut not_transcoding = Vec::new();
                for s in sessions.values_mut() {
                    if !s.advance_position(now) {
                        continue;
                    }
                    let Some(progress) = &s.automatic_progress else {
                        continue;
                    };
                    let playing = s.now_playing_item.as_deref();
                    payloads.push(playback_event_payload(
                        &PlaybackSession::of(s),
                        progress.item_id,
                        s.play_state.position_ticks,
                        playing.and_then(NowPlayingItem::media_info).as_ref(),
                        playing
                            .and_then(|item| item.row.as_ref())
                            .map(playback_library_item)
                            .as_ref(),
                        progress.play_session_id.as_deref(),
                        true,
                    ));
                    if s.play_state.play_method != Some(PlayMethod::Transcode) {
                        not_transcoding.push(s.device_id.clone());
                    }
                }
                for device_id in not_transcoding {
                    set_device_transcoding_info(sessions, &device_id, None);
                }
                payloads
            })
            .await
        {
            Ok(payloads) => payloads,
            Err(err) => {
                warn!(%err, "cannot save automatic progress");
                return;
            }
        };
        for payload in &payloads {
            let _ = self
                .event_manager
                .publish("PlaybackProgress", payload)
                .await;
        }
        // Once for them all: it names no session, and one each could overflow
        // the channel when many play.
        if !payloads.is_empty() {
            self.raise(SessionEvent::PlaybackProgress { is_automated: true });
        }
    }

    /// Computes the session key the pool is indexed by (C# `GetSessionKey`:
    /// `appName + deviceId + userId.ToString("N")`, `Guid.Empty` for a session
    /// with no user).
    ///
    /// The user is part of the key because the client name and the device id
    /// come from the request headers, not from the access token: without it,
    /// any signed-in user sending another user's pair took over that user's
    /// session (upstream commit b1e3cf1341, in v12.0-rc7).
    fn session_key(app_name: &str, device_id: &str, user_id: Uuid) -> String {
        format!("{app_name}{device_id}{}", user_id.simple())
    }

    /// The stable session id derived from the session key (C#
    /// `key.GetMD5().ToString("N")`) — the shared
    /// [`get_md5`](ferrofin_common::extensions::get_md5) reproduces the .NET `Guid`;
    /// `simple()` renders it as 32 lowercase hex digits without dashes.
    fn session_id_for_key(key: &str) -> String {
        ferrofin_common::extensions::get_md5(key)
            .simple()
            .to_string()
    }

    /// Records session activity, creating the session on first contact
    /// (C# `LogSessionActivity` → `GetSessionInfo`/`CreateSessionInfo`).
    ///
    /// Returns the session as committed (with its stored id and database
    /// timestamps), whether it was idle before this request, and whether this
    /// request created it. The device is read only when the session is new.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_lines)] // C#'s GetSessionInfo and CreateSessionInfo under one guard
    async fn upsert_session(
        &self,
        app_name: &str,
        app_version: &str,
        device_id: &str,
        device_name: &str,
        remote_endpoint: &str,
        user: Option<&UserEntity>,
    ) -> Result<(SessionInfo, bool, bool), ServiceError> {
        if device_id.is_empty() {
            return Err(ServiceError::invalid_input("deviceId is required"));
        }

        let now = Utc::now();
        let process_now_ms = now.timestamp_millis();
        let user_id = match user {
            // C# `SessionInfo.UserId` is `Guid.Empty` when no user is signed in.
            None => Uuid::nil(),
            Some(u) => parse_user_id(&u.id)?,
        };
        let first_seen_key = Self::session_key(app_name, device_id, user_id);
        // The pool's key ignores case; a new session's id comes from the key
        // as sent, as C#'s `GetOrAdd` keeps the first casing.
        let key = ordinal_ignore_case_key(&first_seen_key);
        let user_primary_image_tag = self.user_primary_image_tag(user).await;
        let reported_device_name = if device_name.is_empty() {
            DEFAULT_DEVICE_NAME
        } else {
            device_name
        };
        let durable = self.durable_sessions();
        let idle_window_ms = self
            .idle_session_window_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        let user_name_value = user.map(|u| u.username.clone());
        // `touch` records one request on a session. Timestamps here are only
        // markers relative to `process_now_ms`; the row write replaces them
        // with the database clock.
        let touch = |session: &mut SessionInfo, is_new: bool| {
            let was_idle = is_new || now - session.last_activity_date > SESSION_ACTIVITY_INTERVAL;
            session.user_id = user_id;
            session.user_name.clone_from(&user_name_value);
            session
                .user_primary_image_tag
                .clone_from(&user_primary_image_tag);
            session.remote_end_point = Some(remote_endpoint.to_owned());
            session.client = Some(app_name.to_owned());
            session.application_version = Some(app_version.to_owned());
            session.last_activity_date = now;
            session.expires_at_ms = process_now_ms + idle_window_ms;
            session.heartbeat_at_ms = process_now_ms;
            session.pending_idle_window_ms = Some(idle_window_ms);
            if !session.has_custom_device_name || session.device_name.is_none() {
                session.device_name = Some(reported_device_name.to_owned());
            }
            if user.is_none() {
                session.additional_users.clear();
            }
            was_idle
        };

        // Fast path: the session exists in the rows (or the local pool). If it
        // vanishes between the read and the transaction, fall through to the
        // first-contact branch, which re-checks inside its own transaction.
        let known_locally = {
            let sessions = self.sessions.lock().await;
            sessions.contains_key(&key)
        };
        let exists = if known_locally {
            true
        } else {
            self.with_sessions(|sessions| sessions.contains_key(&key))
                .await?
        };
        if exists {
            let touched = self
                .with_sessions_mut(None, |sessions| {
                    sessions.get_mut(&key).map(|session| {
                        let was_idle = touch(session, false);
                        (was_idle, false)
                    })
                })
                .await?;
            if let Some((was_idle, is_new)) = touched {
                let session = {
                    let sessions = self.sessions.lock().await;
                    sessions.get(&key).cloned()
                }
                .ok_or_else(|| ServiceError::not_found(format!("session {key}")))?;
                if let Some(user) = user {
                    self.stamp_user_activity(user, user_id, now).await?;
                }
                if was_idle {
                    self.raise(SessionEvent::SessionActivity);
                }
                return Ok((session, was_idle, is_new));
            }
        }

        // First contact. The device is read only now, and without the guard,
        // so a request on a known session reads nothing from it.
        let custom_name = self
            .device_manager
            .get_device_options(device_id)
            .await?
            .and_then(|o| o.custom_name);
        let device_capabilities = self
            .device_manager
            .get_capabilities(Some(device_id))
            .await?;

        // SQLite's in-process gate is already held by the authenticate path
        // that called this; PostgreSQL takes the per-user advisory lock in the
        // insert transaction instead.
        let admission_user = user
            .filter(|u| durable && u.max_active_sessions >= 1)
            .map(|_| user_id);
        let outcome = self
            .with_sessions_mut(
                admission_user,
                |sessions| -> Result<(bool, bool), ServiceError> {
                    if let Some(session) = sessions.get_mut(&key) {
                        return Ok((touch(session, false), false));
                    }
                    if let Some(user) = user
                        && admission_user.is_some()
                    {
                        let active = sessions.values().filter(|s| s.user_id == user_id).count();
                        if i64::try_from(active).unwrap_or(i64::MAX) >= user.max_active_sessions {
                            warn!(
                                username = %user.username,
                                user_id = %user.id,
                                reason = "max_sessions",
                                "login failed"
                            );
                            return Err(ServiceError::Forbidden(
                                "user is at their maximum number of sessions".to_owned(),
                            ));
                        }
                    }
                    let (device_name, has_custom) = match custom_name {
                        Some(name) if !name.is_empty() => (name, true),
                        _ => (reported_device_name.to_owned(), false),
                    };
                    let mut session = SessionInfo {
                        id: Self::session_id_for_key(&first_seen_key),
                        user_id,
                        user_name: user_name_value.clone(),
                        client: Some(app_name.to_owned()),
                        device_id: device_id.to_owned(),
                        device_name: Some(device_name),
                        application_version: Some(app_version.to_owned()),
                        remote_end_point: Some(remote_endpoint.to_owned()),
                        server_id: Some(self.server_id.clone()),
                        has_custom_device_name: has_custom,
                        last_activity_date: now,
                        last_playback_check_in: ferrofin_model::json::datetime::dotnet_min(),
                        last_playback_check_in_position_ticks: None,
                        last_paused_date: None,
                        now_playing_item_id: None,
                        now_playing_item: None,
                        play_state: PlayerStateInfo::default(),
                        playlist_item_id: None,
                        now_playing_queue: Vec::new(),
                        now_viewing_item: None,
                        user_primary_image_tag: None,
                        additional_users: Vec::new(),
                        capabilities: device_capabilities.clone(),
                        transcoding_info: None,
                        automatic_progress: None,
                        pending_idle_window_ms: None,
                        row_version: 0,
                        owner_instance_id: None,
                        owner_expires_at_ms: 0,
                        socket_count: 0,
                        expires_at_ms: 0,
                        heartbeat_at_ms: 0,
                    };
                    let was_idle = touch(&mut session, true);
                    sessions.insert(key.clone(), session);
                    Ok((was_idle, true))
                },
            )
            .await??;
        let (was_idle, is_new) = outcome;
        let session = {
            let sessions = self.sessions.lock().await;
            sessions.get(&key).cloned()
        }
        .ok_or_else(|| ServiceError::not_found(format!("session {key}")))?;
        if is_new {
            let payload = self.event_payload(&session, false);
            // C# `OnSessionStarted` publishes `SessionStarted`; consumers are
            // registered on the injected event manager.
            let _ = self.event_manager.publish("SessionStarted", &payload).await;
            self.raise(SessionEvent::SessionStarted);
        }
        // Upstream saves the user after `GetSessionInfo` has registered (and
        // announced) the session, and a failed save fails the request; only a
        // concurrency conflict, which this write cannot raise, is swallowed.
        if let Some(user) = user {
            self.stamp_user_activity(user, user_id, now).await?;
        }
        if was_idle {
            self.raise(SessionEvent::SessionActivity);
        }

        Ok((session, was_idle, is_new))
    }

    /// `LogSessionActivity`'s user stamp (`SessionManager.cs:262-275`): when
    /// the user was last active more than [`USER_ACTIVITY_STAMP_INTERVAL`]
    /// before `now` (never counts), their `LastActivityDate` becomes `now`.
    /// Upstream reads that date from its in-memory user, which its own save
    /// keeps current; `user` here can be the auth cache's copy, read before
    /// the last stamp, so the later of its date and the last stamp this
    /// manager made decides.
    async fn stamp_user_activity(
        &self,
        user: &UserEntity,
        user_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), ServiceError> {
        let stamped = self
            .user_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&user_id)
            .copied();
        if stamped
            .max(user.last_activity_date)
            .is_some_and(|last| now - last <= USER_ACTIVITY_STAMP_INTERVAL)
        {
            return Ok(());
        }
        self.user_manager.record_user_activity(user, now).await?;
        self.user_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(user_id, now);
        Ok(())
    }

    /// `GetSessionInfo`'s `UserPrimaryImageTag = user?.ProfileImage is null ?
    /// null : GetImageCacheTag(user)`, read before the session guard is taken:
    /// `None` with no user, when they have no profile image, or when it cannot
    /// be read (upstream logs that and goes on, as here).
    async fn user_primary_image_tag(&self, user: Option<&UserEntity>) -> Option<String> {
        let user = user?;
        match self.user_manager.user_primary_image_tag(user).await {
            Ok(tag) => tag,
            // Every request on the session reads it, so a lasting failure must
            // not log at a level that scales with request rate (LOGGING.md).
            Err(error) => {
                debug!(user_id = %user.id, %error, "profile image tag unavailable");
                None
            }
        }
    }

    /// Looks up a live session by its **session id** (not key), cloning a
    /// snapshot. C# `GetSession(sessionId)`.
    async fn get_session_snapshot(&self, session_id: &str) -> Result<SessionInfo, ServiceError> {
        self.with_sessions(|sessions| {
            sessions
                .values()
                .find(|s| s.id == session_id)
                .cloned()
                .ok_or_else(|| ServiceError::not_found(format!("session {session_id}")))
        })
        .await?
    }

    /// Looks up a live session by its **session id**, copying out what a
    /// playback report reads ([`PlaybackSession`]). C# `GetSession(sessionId)`.
    async fn playback_session(&self, session_id: &str) -> Result<PlaybackSession, ServiceError> {
        self.with_sessions(|sessions| {
            sessions
                .values()
                .find(|s| s.id == session_id)
                .map(PlaybackSession::of)
                .ok_or_else(|| ServiceError::not_found(format!("session {session_id}")))
        })
        .await?
    }

    /// Resolves the primary + additional users of a session (C# `GetUsers`).
    async fn users_for(&self, session: &PlaybackSession) -> Result<Vec<UserEntity>, ServiceError> {
        let mut users = Vec::new();
        if session.user_id.is_nil() {
            return Ok(users);
        }
        let primary = self
            .user_manager
            .get_user_by_id(session.user_id)
            .await?
            .ok_or_else(|| ServiceError::not_found("user not found"))?;
        users.push(primary);
        for &extra in &session.additional_user_ids {
            if let Some(u) = self.user_manager.get_user_by_id(extra).await? {
                users.push(u);
            }
        }
        Ok(users)
    }

    /// The users, primary and additional, of every session [`Self::broadcast`]
    /// can deliver to: one with a registered bus sink.
    async fn receiving_user_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        self.with_sessions(|sessions| {
            let mut ids = Vec::new();
            for session in sessions.values().filter(|s| self.has_live_controller(s)) {
                let users = std::iter::once(session.user_id)
                    .chain(session.additional_users.iter().map(|u| u.user_id));
                for id in users {
                    if !id.is_nil() && !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            ids
        })
        .await
    }

    /// Sends a pre-serialized message to a set of sessions, matching them with a
    /// predicate over a snapshot.
    ///
    /// The session lock is **never held while delivering**: the matching
    /// sessions' ids are snapshotted under the lock, the guard is dropped, and
    /// only then are the messages handed to the bus. Holding it there would
    /// serialize every session operation (playback reports, `upsert_session`,
    /// capability reports) behind the delivery.
    async fn broadcast<P>(
        &self,
        message_type: SessionMessageType,
        data: &str,
        mut predicate: P,
    ) -> Result<(), ServiceError>
    where
        P: FnMut(&SessionInfo) -> bool,
    {
        let Some(bus) = &self.bus else {
            return Ok(());
        };
        // Every matching session with a registered bus sink, in the pool's
        // iteration order. One without a sink is dropped here: `bus.send` would
        // miss the map and return `false`, so skipping it delivers the same
        // messages to the same clients while costing nothing. That matters
        // because the session pool holds every client active within the idle
        // window (`session_idle_hours`), live or not.
        let targets: Vec<String> = self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .filter(|s| predicate(s))
                    .filter(|s| bus.is_connected(&s.id))
                    .map(|s| s.id.clone())
                    .collect()
            })
            .await?;
        if targets.is_empty() {
            // Nobody can receive it — don't pay to build a message that would be
            // dropped (Jellyfin's `SendMessageToUserSessions(…, Func<T> dataFn,
            // …)` overload exists for exactly this).
            return Ok(());
        }

        let payload = envelope_text(message_type, data)?;
        for session_id in targets {
            bus.send(&session_id, payload.clone());
        }
        Ok(())
    }

    /// The item a playback report's user data is kept against — port of
    /// `SessionManager.GetProgressItem` (`SessionManager.cs:742-756`): a
    /// client playing another version of the item it shows reports the shown
    /// item as `ItemId` and the version played as `MediaSourceId`, and the
    /// version's own progress is what is kept. A media source id that is the
    /// item's own, or no version of it, keeps the item. Costs nothing unless
    /// the two ids differ; then the item and its version group are read
    /// ([`crate::video_versions::VersionRows`]).
    async fn progress_item(
        &self,
        item_id: Uuid,
        media_source_id: Option<&str>,
    ) -> Result<Uuid, ServiceError> {
        use crate::video_versions::{DbVersionReader, VersionRowReader as _, VersionRows};
        let Some(source) = media_source_id
            .and_then(|id| Uuid::parse_str(id).ok())
            .filter(|id| *id != item_id)
        else {
            return Ok(item_id);
        };
        let reader = DbVersionReader(&self.db);
        let rows = reader.rows_by_id(&[item_id]).await?;
        let Some(item) = rows.first().filter(|row| {
            crate::item_type_lookup::kind_from_type_name(&row.type_)
                .is_some_and(crate::kinds::is_video)
        }) else {
            return Ok(item_id);
        };
        let versions = VersionRows::load(&reader, &[item]).await?;
        Ok(versions
            .alternate_version(item, source)
            .and_then(|version| Uuid::parse_str(&version.id).ok())
            .unwrap_or(item_id))
    }

    /// The final play-state save of a stop, per session user (C#
    /// `OnPlaybackStopped(user, item, positionTicks, playbackFailed)`); the
    /// user-data manager announces each save to the user's devices.
    async fn save_stopped_play_state(
        &self,
        session: &PlaybackSession,
        info: &PlaybackStopInfo,
    ) -> Result<(), ServiceError> {
        let progress_item = self
            .progress_item(info.item_id, info.media_source_id.as_deref())
            .await?;
        for user in self.users_for(session).await? {
            let user_id = parse_user_id(&user.id)?;
            self.user_data_manager
                .update_play_state_with_reason(
                    user_id,
                    progress_item,
                    info.position_ticks,
                    ferrofin_model::entities::UserDataSaveReason::PlaybackFinished,
                )
                .await?;
        }
        Ok(())
    }

    /// Expands one cast item id into the ids a client can actually play — port
    /// of C# `TranslateItemForPlayback`.
    ///
    /// A folder (series, season, album, box set, playlist, …) becomes its
    /// recursive non-folder, non-virtual children; an "item by name" (genre,
    /// studio, person, year, artist) becomes the items tagged with it. Anything
    /// else is itself. Both expansions sort by `SortName`, matching upstream, so
    /// the receiving client gets the queue in playing order.
    ///
    /// An id that resolves to nothing contributes nothing (C# logs and returns
    /// an empty array rather than failing the whole command).
    async fn translate_item_for_playback(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let mut out = Vec::new();
        for (member_id, member) in self.flatten_linked_containers(id, user).await? {
            out.extend(
                self.expand_one_for_playback(member_id, &member, user)
                    .await?,
            );
        }
        Ok(out)
    }

    /// Replaces a box set / playlist with the items it links to, in order,
    /// repeating for a nested one.
    ///
    /// Their membership is manual `LinkedChildren` edges, **not** the
    /// physical `AncestorIds` closure the recursive child query walks — so the
    /// folder expansion below cannot see it and a box set would resolve to an
    /// empty queue. Anything else passes straight through.
    /// Carries `(id, row)` pairs, not ids: the caller needs each item's kind and
    /// `IsFolder` next, so re-fetching them there would double every read — and
    /// pairing the id it was *looked up by* means no step ever has to re-parse
    /// `BaseItems.Id` back out of the row (see the `expect`-free contract note
    /// on the child loop).
    ///
    /// Members come back in `SortName` order, not playlist link order, which
    /// *is* upstream's behaviour and was checked rather than assumed:
    /// `TranslateItemForPlayback` calls `Folder.GetItemList`, which for a
    /// recursive query goes to `Folder.QueryRecursive` -> the repository with
    /// the request's `OrderBy`. `Playlist.GetRecursiveChildren` (which would
    /// preserve link order) is not on that path. So a cast playlist plays
    /// alphabetically on both servers, even though `/Playlists/{id}/Items`
    /// serves link order.
    async fn flatten_linked_containers(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
    ) -> Result<Vec<(Uuid, BaseItemEntity)>, ServiceError> {
        /// A box set inside a box set is legal; a cycle is not, but the depth
        /// cap makes one terminate anyway.
        const MAX_NESTING: usize = 4;

        let Some(root) = self.library_manager.get_item_by_id(id).await? else {
            error!(item_id = %id, "nonexistent item id passed to play translation");
            return Ok(Vec::new());
        };
        // Ordering matters (this is a play queue), so dedup with a side set
        // rather than by collecting into one. Upstream dedupes the same way,
        // accumulating recursive children into a keyed map.
        let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
        seen.insert(id);
        let mut frontier = vec![(id, root)];
        for _ in 0..MAX_NESTING {
            if !frontier
                .iter()
                .any(|(_, item)| Self::is_linked_container(item))
            {
                break;
            }
            let mut next = Vec::with_capacity(frontier.len());
            for (item_id, item) in frontier {
                if !Self::is_linked_container(&item) {
                    next.push((item_id, item));
                    continue;
                }
                // One query for the whole container: `get_item_list` takes the
                // same query as `get_item_ids` but returns the rows, so the
                // members do not each cost a second single-row read.
                //
                // The non-recursive parent query is the one that merges manual
                // linked children (see `translate_query`).
                let children = self
                    .library_manager
                    .get_item_list(&InternalItemsQuery {
                        parent_id: item_id,
                        is_virtual_item: Some(false),
                        user: user.cloned().map(Arc::new),
                        order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
                        ..InternalItemsQuery::default()
                    })
                    .await?;
                for child in children {
                    // Never degrade an unparseable id to the nil GUID (see
                    // `fc01259`): a nil `parent_id` does not scope to nothing,
                    // it makes `translate_query` drop the parent predicate
                    // altogether — which would cast the entire library.
                    let Ok(child_id) = Uuid::parse_str(&child.id) else {
                        error!(
                            raw_id = %child.id,
                            "skipping a play-translation child whose stored id is not a guid"
                        );
                        continue;
                    };
                    // A member reachable twice (linked directly *and* through a
                    // nested container) belongs in the queue once.
                    if seen.insert(child_id) {
                        next.push((child_id, child));
                    }
                }
            }
            frontier = next;
        }
        Ok(frontier)
    }

    /// Whether this item's members are manual `LinkedChildren` edges
    /// rather than the physical `AncestorIds` closure.
    fn is_linked_container(item: &BaseItemEntity) -> bool {
        matches!(
            crate::item_type_lookup::kind_from_type_name(&item.type_),
            Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
        )
    }

    /// The playable ids behind one already-flattened, already-loaded item.
    ///
    /// `id` is the id the row was looked up by, so this never re-derives it
    /// from `BaseItems.Id` and cannot degrade it (`fc01259`).
    async fn expand_one_for_playback(
        &self,
        id: Uuid,
        item: &BaseItemEntity,
        user: Option<&UserEntity>,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let kind = crate::item_type_lookup::kind_from_type_name(&item.type_);

        // The persisted `IsFolder` column is authoritative for a specific row;
        // the kind is the class-level default (see `kinds::is_folder`).
        let by_name = kind.is_some_and(crate::kinds::is_item_by_name);
        if !item.is_folder && !by_name {
            return Ok(vec![id]);
        }

        let mut query = InternalItemsQuery {
            recursive: true,
            is_folder: Some(false),
            is_virtual_item: Some(false),
            user: user.cloned().map(Arc::new),
            order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
            ..InternalItemsQuery::default()
        };
        if by_name {
            // `IItemByName.GetTaggedItems` — the filter field differs per kind,
            // and a genre keeps to its side of the video/music split.
            match kind {
                Some(BaseItemKind::Genre) => {
                    query.genre_ids = vec![id];
                    query.exclude_item_types = vec![
                        BaseItemKind::MusicVideo,
                        BaseItemKind::Audio,
                        BaseItemKind::MusicAlbum,
                        BaseItemKind::MusicArtist,
                    ];
                }
                Some(BaseItemKind::MusicGenre) => {
                    query.genre_ids = vec![id];
                    query.include_item_types = vec![
                        BaseItemKind::MusicVideo,
                        BaseItemKind::Audio,
                        BaseItemKind::MusicAlbum,
                        BaseItemKind::MusicArtist,
                    ];
                }
                Some(BaseItemKind::Studio) => query.studio_ids = vec![id],
                Some(BaseItemKind::Person) => query.person_ids = vec![id],
                Some(BaseItemKind::MusicArtist) => {
                    query.include_item_types = vec![
                        BaseItemKind::Audio,
                        BaseItemKind::MusicVideo,
                        BaseItemKind::MusicAlbum,
                    ];
                    query.artist_ids = vec![id];
                }
                Some(BaseItemKind::Year) => {
                    // `int.TryParse(Name, NumberStyles.Integer, …)`: a year row
                    // stores its year as its name, not as a `ProductionYear`.
                    let Some(year) = item.name.as_deref().and_then(|name| {
                        name.trim_matches(|c| matches!(c, '\t'..='\r' | ' '))
                            .parse()
                            .ok()
                    }) else {
                        return Ok(Vec::new());
                    };
                    query.years = vec![year];
                }
                // Not a by-name kind after all — fall back to the folder path.
                _ => query.ancestor_ids = vec![id],
            }
            // `.Where(i => i is not IItemByName)`: a music genre also tags its
            // by-name artists, rows that are not folders and have no sources.
            // Applied to the query's type lists instead (an include list
            // overrides an exclude list; each one above keeps a playable
            // kind); the query has no paging, so the same rows remain.
            if query.include_item_types.is_empty() {
                query
                    .exclude_item_types
                    .extend(crate::kinds::ITEM_BY_NAME_KINDS);
            } else {
                query
                    .include_item_types
                    .retain(|kind| !crate::kinds::is_item_by_name(*kind));
            }
        } else {
            query.ancestor_ids = vec![id];
            // With no user the rows are not grouped, and tie in another order.
            query.drive_from_parent_subtree = user.is_some();
        }
        self.library_manager.get_item_ids(&query).await
    }

    /// Expands a cast instant-mix seed into the mix — port of C#
    /// `TranslateItemForInstantMix`. Without a wired [`MusicManager`] the seed
    /// item is played on its own rather than the command failing.
    async fn translate_item_for_instant_mix(
        &self,
        id: Uuid,
        user_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let Some(music) = self.music_manager.as_ref() else {
            error!(item_id = %id, "no music manager wired — instant-mix cast plays the seed item");
            return Ok(vec![id]);
        };
        let mix = music
            .get_instant_mix_from_item(id, user_id, &DtoOptions::default())
            .await?;
        Ok(mix
            .iter()
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect())
    }

    /// Rewrites a cast [`PlayRequest`] the way C# `SendPlayCommand` does before
    /// it reaches the wire: expand the item ids, resolve `PlayInstantMix` /
    /// `PlayShuffle` into a concrete `PlayNow` list, extend a lone episode into
    /// the rest of its series when the target user auto-plays next episodes,
    /// and stamp the controlling user.
    async fn translate_play_request(
        &self,
        controlling_session_id: &str,
        target: &SessionInfo,
        command: &PlayRequest,
    ) -> Result<PlayRequest, ServiceError> {
        let user = if target.user_id.is_nil() {
            None
        } else {
            self.user_manager.get_user_by_id(target.user_id).await?
        };
        let user_id = user.as_ref().map(|_| target.user_id);

        // Both translators start with `GetItemById(id)`, which throws
        // `ArgumentException` for the nil id: a 400, whatever the other ids.
        if command.item_ids.iter().any(Uuid::is_nil) {
            return Err(ServiceError::invalid_input("Guid can't be empty"));
        }

        let mut translated = command.clone();
        let mut items: Vec<Uuid> = Vec::new();
        if command.play_command == PlayCommand::PlayInstantMix {
            for id in &command.item_ids {
                items.extend(self.translate_item_for_instant_mix(*id, user_id).await?);
            }
            translated.play_command = PlayCommand::PlayNow;
        } else {
            for id in &command.item_ids {
                items.extend(self.translate_item_for_playback(*id, user.as_ref()).await?);
            }
        }

        if command.play_command == PlayCommand::PlayShuffle {
            shuffle(&mut items);
            translated.play_command = PlayCommand::PlayNow;
        }
        translated.item_ids = items;

        // C# `GetPlayAccess` is the `EnableMediaPlayback` permission and nothing
        // item-specific, so one check covers the whole list.
        if let Some(user) = user.as_ref()
            && !translated.item_ids.is_empty()
            && !has_permission(
                self.db.pool(),
                &user.id,
                PermissionKind::EnableMediaPlayback,
            )
            .await?
        {
            return Err(ServiceError::invalid_input(format!(
                "{} is not allowed to play media.",
                user.username
            )));
        }

        if let Some(user) = user.as_ref()
            && user.enable_next_episode_auto_play
            && translated.item_ids.len() == 1
            && let Some(rest) = self.episodes_from(translated.item_ids[0], user).await?
        {
            translated.item_ids = rest;
        }

        if !controlling_session_id.is_empty()
            && let Ok(controller) = self.get_session_snapshot(controlling_session_id).await
            && !controller.user_id.is_nil()
        {
            translated.controlling_user_id = controller.user_id;
        }
        Ok(translated)
    }

    /// The episodes of `episode_id`'s series from that episode onward, or `None`
    /// when it is not an episode with a series or the list is empty: C#
    /// `SendPlayCommand`'s `EnableNextEpisodeAutoPlay` branch,
    /// `episode.Series.GetEpisodes(user, …, user.DisplayMissingEpisodes)
    /// .Where(i => !i.IsVirtualItem).SkipWhile(i => !i.Id.Equals(episode.Id))`.
    ///
    /// `Series.GetEpisodes` reads the seasons and episodes under the series'
    /// presentation key for `user`, and lists them season by season
    /// ([`series_episode_rows`]). Its rows are read whole here, for their
    /// `IsVirtualItem`.
    async fn episodes_from(
        &self,
        episode_id: Uuid,
        user: &UserEntity,
    ) -> Result<Option<Vec<Uuid>>, ServiceError> {
        let Some(item) = self.library_manager.get_item_by_id(episode_id).await? else {
            return Ok(None);
        };
        if crate::item_type_lookup::kind_from_type_name(&item.type_) != Some(BaseItemKind::Episode)
        {
            return Ok(None);
        }
        let Some(series) = self.episode_series(&item).await? else {
            return Ok(None);
        };
        let Some(series_id) = relation_id(Some(&series.id)) else {
            return Ok(None);
        };
        let rows = self
            .library_manager
            .get_item_list(&InternalItemsQuery {
                user: Some(Arc::new(user.clone())),
                series_presentation_unique_key: Some(presentation_key(&series).to_owned()),
                include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Season],
                order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
                // `if (!shouldIncludeMissingEpisodes) query.IsMissing = false`.
                is_missing: (!user.display_missing_episodes).then_some(false),
                ..InternalItemsQuery::default()
            })
            .await?;
        let include_specials = match &self.config {
            Some(config) => {
                config
                    .configuration()
                    .await?
                    .display_specials_within_seasons
            }
            None => {
                crate::configuration_manager::default_server_configuration()
                    .display_specials_within_seasons
            }
        };
        let library = &self.library_manager;
        let episodes = series_episode_rows(rows, None, series_id, include_specials, |id| {
            library.get_item_by_id(id)
        })
        .await?;
        let rest: Vec<Uuid> = episodes
            .iter()
            .filter(|episode| !episode.is_virtual_item)
            .filter_map(|episode| Uuid::parse_str(&episode.id).ok())
            .skip_while(|id| *id != episode_id)
            .collect();
        Ok((!rest.is_empty()).then_some(rest))
    }

    /// `Episode.Series`: the row its `SeriesId` names, else
    /// `FindParent<Series>()`'s, the first series up its `ParentId` chain;
    /// `None` when that row is missing or not a series (`as Series`).
    async fn episode_series(
        &self,
        episode: &BaseItemEntity,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        let is_series = |row: &BaseItemEntity| {
            crate::item_type_lookup::kind_from_type_name(&row.type_) == Some(BaseItemKind::Series)
        };
        if let Some(id) = relation_id(episode.series_id.as_deref()) {
            return Ok(self
                .library_manager
                .get_item_by_id(id)
                .await?
                .filter(|row| is_series(row)));
        }
        let mut seen = std::collections::HashSet::new();
        let mut parent = relation_id(episode.parent_id.as_deref());
        while let Some(id) = parent.filter(|id| seen.insert(*id)) {
            let Some(row) = self.library_manager.get_item_by_id(id).await? else {
                return Ok(None);
            };
            if is_series(&row) {
                return Ok(Some(row));
            }
            parent = relation_id(row.parent_id.as_deref());
        }
        Ok(None)
    }

    /// The filter belongs to the requested user, which may differ from an
    /// administrator/API-key caller. A missing user yields no cast targets.
    /// `known` is that user's row when the caller already read it.
    async fn shared_device_control_for(
        &self,
        id: Uuid,
        known: Option<&UserEntity>,
    ) -> Result<Option<bool>, ServiceError> {
        let stored_id = match known {
            Some(user) => user.id.clone(),
            None => match self.user_manager.get_user_by_id(id).await? {
                Some(user) => user.id,
                None => return Ok(None),
            },
        };
        Ok(Some(
            cached_permission(
                &self.db,
                &stored_id,
                PermissionKind::EnableSharedDeviceControl,
            )
            .await?,
        ))
    }

    /// A playing session's `NowPlayingItem`: the part of C#
    /// `UpdateNowPlayingItem` that builds it. An `IHasMediaSources` item looks
    /// up the media source the report names through `GetMediaSource`. An empty
    /// `MediaSourceId` means the item's own id, as upstream fills it in first.
    /// [`Self::get_item_info`] builds the trimmed item with that source's
    /// streams. `RunTimeTicks` is the source's runtime when a source was found,
    /// else the item's.
    ///
    /// It runs once per item a report names, on the first listing that shows
    /// it ([`Self::shown_now_playing_item`]); upstream runs it on the report.
    /// A lookup that fails costs the item its streams, and a failed build the
    /// whole item, until a report names the item again. Upstream fails the
    /// report.
    async fn now_playing_item(
        &self,
        item: &BaseItemEntity,
        now_playing: &NowPlaying,
    ) -> Option<BaseItemDto> {
        let item_id = now_playing.item_id;
        let kind = crate::item_type_lookup::kind_from_type_name(&item.type_);
        let mut media_source = None;
        if kind.is_some_and(crate::kinds::implements_has_media_sources)
            && let Some(sources) = &self.media_sources
        {
            let media_source_id = now_playing
                .media_source_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map_or_else(|| item_id.simple().to_string(), str::to_owned);
            match sources
                .get_media_source(
                    item,
                    &media_source_id,
                    now_playing.live_stream_id.as_deref(),
                    false,
                )
                .await
            {
                Ok(found) => media_source = found,
                Err(error) => {
                    debug!(%error, %item_id, "now-playing media source not resolved");
                }
            }
        }
        let mut info = match self.get_item_info(item, media_source.as_ref()).await {
            Ok(info) => info?,
            Err(error) => {
                debug!(%error, %item_id, "now-playing item not built");
                return None;
            }
        };
        info.run_time_ticks = media_source
            .as_ref()
            .map_or(item.run_time_ticks, |source| source.run_time_ticks);
        Some(info)
    }

    /// The `NowPlayingItem` a session shows for `playing`: a reported `Item`
    /// as sent, else the library item, built by the first call and copied by
    /// the later ones; calls at the same moment share the one build, which
    /// reads the item's version group once for its media-source lookup and
    /// its DTO ([`crate::video_versions::reading_groups_once`]). `None` when
    /// the build failed.
    async fn shown_now_playing_item(&self, playing: &NowPlayingItem) -> Option<Arc<BaseItemDto>> {
        if let Some(item) = &playing.reported {
            return Some(Arc::clone(item));
        }
        let row = playing.row.as_ref()?;
        playing
            .built
            .get_or_init(|| async {
                crate::video_versions::reading_groups_once(
                    self.now_playing_item(row, &playing.report),
                )
                .await
                .map(Arc::new)
            })
            .await
            .clone()
    }

    /// Port of C# `SessionManager.GetItemInfo`: the item as a session shows it,
    /// built with [`ITEM_INFO_DTO_OPTIONS`] and no user, its `MediaStreams`
    /// those of `media_source` when there is one. `None` when the DTO service
    /// builds nothing for the item.
    async fn get_item_info(
        &self,
        item: &BaseItemEntity,
        media_source: Option<&MediaSourceInfo>,
    ) -> Result<Option<BaseItemDto>, ServiceError> {
        let mut built = self
            .dto_service
            .get_base_item_dtos(
                std::slice::from_ref(item),
                &ITEM_INFO_DTO_OPTIONS,
                None,
                None,
                true,
            )
            .await?;
        let Some(mut info) = built.pop() else {
            return Ok(None);
        };
        if let Some(source) = media_source {
            info.media_streams = Some(source.media_streams.clone());
        }
        Ok(Some(info))
    }

    /// Resolve device permissions once per session list, after releasing the
    /// session mutex; no device/database work runs under that lock.
    async fn retain_accessible_session_devices(
        &self,
        user: &UserEntity,
        result: &mut Vec<(SessionInfoDto, SessionItems)>,
    ) -> Result<(), ServiceError> {
        let ids: Vec<&str> = result
            .iter()
            .filter_map(|(dto, _)| dto.device_id.as_deref().filter(|id| !id.trim().is_empty()))
            .collect();
        let allowed = self.device_manager.can_access_devices(user, &ids).await?;
        let permitted: std::collections::HashSet<String> = ids
            .into_iter()
            .zip(allowed)
            .filter(|(_, allow)| *allow)
            .map(|(id, _)| id.to_owned())
            .collect();
        result.retain(|(dto, _)| {
            dto.device_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty() || permitted.contains(id))
        });
        Ok(())
    }

    /// Sends a message to one controllable session, enforcing the controller's
    /// permission when a controlling session is named (C# `AssertCanControl`).
    async fn send_to_controllable(
        &self,
        controlling_session_id: &str,
        session_id: &str,
        message_type: SessionMessageType,
        data: &str,
    ) -> Result<(), ServiceError> {
        // Ensure the target session exists (C# `GetSessionToRemoteControl` throws
        // `ResourceNotFoundException` → 404 when it doesn't). Jellyfin does NOT gate
        // command *delivery* on remote-control support — it hands the message to
        // whatever controllers the session has (none → a no-op) and returns 204 — so
        // neither do we; the guard here previously rejected controller-less sessions
        // that Jellyfin accepts.
        self.assert_can_control(controlling_session_id, session_id)
            .await?;
        self.broadcast(message_type, data, |s| s.id == session_id)
            .await
    }
}

#[async_trait]
impl SessionManager for FerrofinSessionManager {
    async fn log_session_activity(
        &self,
        app_name: &str,
        app_version: &str,
        device_id: &str,
        device_name: &str,
        remote_endpoint: &str,
        user: Option<&UserEntity>,
    ) -> Result<SessionInfoDto, ServiceError> {
        let (session, _, _) = self
            .upsert_session(
                app_name,
                app_version,
                device_id,
                device_name,
                remote_endpoint,
                user,
            )
            .await?;
        Ok(self.to_dto(&session))
    }

    async fn log_session_activity_id(
        &self,
        app_name: &str,
        app_version: &str,
        device_id: &str,
        device_name: &str,
        remote_endpoint: &str,
        user: Option<&UserEntity>,
    ) -> Result<Option<String>, ServiceError> {
        let (session, _, _) = self
            .upsert_session(
                app_name,
                app_version,
                device_id,
                device_name,
                remote_endpoint,
                user,
            )
            .await?;
        Ok(Some(session.id))
    }

    async fn on_device_options_updated(&self, device_id: &str, custom_name: Option<&str>) {
        let custom_name = custom_name.filter(|name| !name.trim().is_empty());
        if let Err(err) = self
            .with_sessions_mut(None, |sessions| {
                for session in sessions.values_mut().filter(|s| s.device_id == device_id) {
                    session.has_custom_device_name = custom_name.is_some();
                    if let Some(name) = custom_name {
                        session.device_name = Some(name.to_owned());
                    }
                }
            })
            .await
        {
            warn!(%err, "could not rename the device on its live sessions");
        }
    }

    async fn on_playback_start(&self, info: &PlaybackStartInfo) -> Result<(), ServiceError> {
        let session_id = info
            .session_id
            .as_deref()
            .ok_or_else(|| ServiceError::invalid_input("sessionId is required"))?;
        let session = self.playback_session(session_id).await?;

        // A live stream this playback holds is registered against both of the
        // ids the client may later report a stop under (C#
        // `UpdateLiveStreamActiveSessionMappings`).
        if let Some(live_stream_id) = info.live_stream_id.as_deref() {
            self.update_live_stream_session_mapping(
                live_stream_id,
                session_id,
                info.play_session_id.as_deref(),
            )
            .await?;
        }

        // Resolve the library item (best-effort): it names the now-playing
        // item and the event payload.
        let item = if info.item_id.is_nil() {
            None
        } else {
            self.library_manager.get_item_by_id(info.item_id).await?
        };

        // The row moves into the now-playing item, which a listing builds. A
        // report naming the library item the session shows keeps it, unless
        // it carries its own `Item` (C# `info.Item = current`).
        let now_playing = match session.kept_now_playing_item(info.item_id) {
            Some(kept) if info.item.is_none() && item.is_some() => Some(kept),
            _ => NowPlayingItem::of(info, item, session.shown_reported_item(info.item_id)),
        };
        let library_row = now_playing.as_deref().and_then(|item| item.row.as_ref());
        let is_library_item = library_row.is_some();
        // C# `Item = libraryItem`.
        let library_item = library_row.map(playback_library_item);

        // C# `OnPlaybackStart`: "User {0} started playback of '{1}' ({2} {3})",
        // logged here so every route that reports a start logs it once, named
        // from `info.Item`, the now-playing item, kept or new.
        if let Some(item) = &now_playing {
            info!(
                user = session.user_name.as_deref(),
                user_id = %session.user_id,
                item_id = %info.item_id,
                item = item.name(),
                device = session.device_name.as_deref(),
                device_id = %session.device_id,
                client = session.client.as_deref(),
                application_version = session.application_version.as_deref(),
                "user started playback",
            );
        }
        // C# `MediaInfo = info.Item`.
        let media_info = now_playing.as_deref().and_then(NowPlayingItem::media_info);

        // Record the now-playing item + start automatic progress.
        self.with_sessions_mut(None, |sessions| {
            if let Some(s) = sessions.values_mut().find(|s| s.id == session_id) {
                s.update_now_playing(now_playing, info, true);
                // `if (info.PlayMethod != PlayMethod.Transcode) ClearTranscodingInfo(session.DeviceId)`.
                if info.play_method != PlayMethod::Transcode {
                    let device_id = s.device_id.clone();
                    set_device_transcoding_info(sessions, &device_id, None);
                }
            }
        })
        .await?;
        self.automatic_progress_restarted.notify_one();

        // Record the start on every session user's data (C# OnPlaybackStart:
        // PlayCount++ and the LastPlayedDate stamp Next Up filters on); the
        // user-data manager announces the save to the user's devices. Only for
        // a library item: C# `if (libraryItem is not null)`.
        if is_library_item {
            let progress_item = self
                .progress_item(info.item_id, info.media_source_id.as_deref())
                .await?;
            for user in self.users_for(&session).await? {
                let user_id = parse_user_id(&user.id)?;
                self.user_data_manager
                    .record_playback_start(user_id, progress_item)
                    .await?;
            }
        }

        let payload = playback_event_payload(
            &session,
            info.item_id,
            info.position_ticks,
            media_info.as_ref(),
            library_item.as_ref(),
            info.play_session_id.as_deref(),
            false,
        );
        let _ = self.event_manager.publish("PlaybackStart", &payload).await;
        self.raise(SessionEvent::PlaybackStart);
        Ok(())
    }

    async fn on_playback_progress(
        &self,
        info: &PlaybackProgressInfo,
        is_automated: bool,
    ) -> Result<(), ServiceError> {
        let session_id = info
            .session_id
            .as_deref()
            .ok_or_else(|| ServiceError::invalid_input("sessionId is required"))?;
        let session = self.playback_session(session_id).await?;

        // Progress re-registers the pairing: a client that starts reporting a
        // play session only after the first progress tick still gets paired.
        if let Some(live_stream_id) = info.live_stream_id.as_deref() {
            self.update_live_stream_session_mapping(
                live_stream_id,
                session_id,
                info.play_session_id.as_deref(),
            )
            .await?;
        }

        // C# `GetNowPlayingItem` and `info.Item = current`: the library item
        // the session already shows is not looked up again, so a steady stream
        // of reports costs no query. A report carrying its own `Item` shows
        // that, as sent.
        let now_playing = match session.kept_now_playing_item(info.item_id) {
            Some(kept) if info.item.is_none() => Some(kept),
            _ => {
                let row = if info.item_id.is_nil() {
                    None
                } else if let Some(row) = session.library_row(info.item_id) {
                    Some(row.clone())
                } else {
                    self.library_manager.get_item_by_id(info.item_id).await?
                };
                NowPlayingItem::of(info, row, session.shown_reported_item(info.item_id))
            }
        };
        let library_row = now_playing.as_deref().and_then(|item| item.row.as_ref());
        let is_library_item = library_row.is_some();
        let library_item = library_row.map(playback_library_item);
        let media_info = now_playing.as_deref().and_then(NowPlayingItem::media_info);
        self.with_sessions_mut(None, |sessions| {
            if let Some(s) = sessions.values_mut().find(|s| s.id == session_id) {
                s.update_now_playing(now_playing, info, !is_automated);
                // `if (info.PlayMethod != PlayMethod.Transcode) ClearTranscodingInfo(session.DeviceId)`.
                if info.play_method != PlayMethod::Transcode {
                    let device_id = s.device_id.clone();
                    set_device_transcoding_info(sessions, &device_id, None);
                }
            }
        })
        .await?;
        self.automatic_progress_restarted.notify_one();

        // Persist play-state for every user on the session (C#
        // `OnPlaybackProgress(user, item, info)` → `UpdatePlayState` and
        // `UpdatePlaybackSettings`, which keeps the reported tracks as the
        // user's "Remember audio/subtitle selections" say). A progress save is
        // not announced (`UserDataChangeNotifier`). Only for a library item:
        // C# `if (libraryItem is not null && !isAutomated)`.
        if is_library_item && !is_automated {
            let progress_item = self
                .progress_item(info.item_id, info.media_source_id.as_deref())
                .await?;
            for user in self.users_for(&session).await? {
                let user_id = parse_user_id(&user.id)?;
                let streams = ferrofin_traits::library::ReportedStreams {
                    audio_stream_index: info.audio_stream_index,
                    subtitle_stream_index: info.subtitle_stream_index,
                    remember_audio: user.remember_audio_selections,
                    remember_subtitles: user.remember_subtitle_selections,
                };
                self.user_data_manager
                    .update_play_progress(user_id, progress_item, info.position_ticks, streams)
                    .await?;
            }
        }

        let payload = playback_event_payload(
            &session,
            info.item_id,
            info.position_ticks,
            media_info.as_ref(),
            library_item.as_ref(),
            info.play_session_id.as_deref(),
            is_automated,
        );
        let _ = self
            .event_manager
            .publish("PlaybackProgress", &payload)
            .await;
        self.raise(SessionEvent::PlaybackProgress { is_automated });
        Ok(())
    }

    async fn on_playback_stopped(&self, info: &PlaybackStopInfo) -> Result<(), ServiceError> {
        let session_id = info
            .session_id
            .as_deref()
            .ok_or_else(|| ServiceError::invalid_input("sessionId is required"))?;
        let session = self.playback_session(session_id).await?;

        // C# `OnPlaybackStopped` refuses a negative position (stalled clients
        // report one), and releases the live stream first so that no tuner
        // leaks. Only the session's automatic progress has stopped by then
        // (`StopAutomaticProgress`): its now-playing item stays.
        if info.position_ticks.is_some_and(|ticks| ticks < 0) {
            self.with_sessions_mut(None, |sessions| {
                if let Some(s) = sessions.values_mut().find(|s| s.id == session_id) {
                    s.automatic_progress = None;
                }
            })
            .await?;
            if let Some(live_stream_id) = info.live_stream_id.as_deref() {
                self.close_live_stream_if_needed(live_stream_id, session_id)
                    .await?;
            }
            return Err(ServiceError::invalid_input(
                "The PlaybackStopInfo's PositionTicks was negative.",
            ));
        }

        // C# `GetNowPlayingItem`: an id the library no longer has (a channel a
        // guide refresh dropped mid-play, an item deleted while it played) is
        // no library item, and nothing is saved for it. Always looked up, not
        // taken from the session's now-playing item as C# can: a row deleted
        // mid-play is then no item, where C#'s cached one makes the save throw.
        let library_item = if info.item_id.is_nil() {
            Ok(None)
        } else {
            self.library_manager.get_item_by_id(info.item_id).await
        };

        self.with_sessions_mut(None, |sessions| {
            if let Some(s) = sessions.values_mut().find(|s| s.id == session_id) {
                if let Some(queue) = &info.now_playing_queue {
                    s.now_playing_queue.clone_from(queue);
                }
                s.playlist_item_id.clone_from(&info.playlist_item_id);
                // `RemoveNowPlayingItem`.
                s.now_playing_item_id = None;
                s.now_playing_item = None;
                s.play_state = PlayerStateInfo::default();
                s.automatic_progress = None;
                let device_id = s.device_id.clone();
                set_device_transcoding_info(sessions, &device_id, None);
            }
        })
        .await?;

        // The save's outcome is kept, not returned at once: the live stream is
        // released and the stop published whatever it was. Upstream skips the
        // release when the save throws; releasing anyway closes that leak.
        let (stopped_item, saved) = match library_item {
            Ok(Some(item)) if !info.failed => (
                Some(item),
                self.save_stopped_play_state(&session, info).await,
            ),
            // No library item, or the playback failed: nothing to save, but a
            // failed playback's item is still named below.
            Ok(item) => (item, Ok(())),
            Err(error) => (None, Err(error)),
        };

        let (name, media_info, library_item) = session.stopped_item(info, stopped_item.as_ref());

        // C# `OnPlaybackStopped`: "User {0} stopped playback of '{1}' at {2}ms
        // ({3} {4})", for a stop with an `info.Item`, named from it.
        // `position_ms` is left out when the client sent no position (upstream
        // writes "unknown"; a numeric field cannot).
        if media_info.is_some() {
            info!(
                user = session.user_name.as_deref(),
                user_id = %session.user_id,
                item_id = %info.item_id,
                item = name.as_deref(),
                position_ms = info.position_ticks.map(|ticks| ticks / TICKS_PER_MS),
                device = session.device_name.as_deref(),
                device_id = %session.device_id,
                client = session.client.as_deref(),
                application_version = session.application_version.as_deref(),
                "user stopped playback",
            );
        }

        // C# `OnPlaybackStopped`: the live stream the client was playing is
        // closed here, not only by an explicit `/LiveStreams/Close`. A client that
        // stops playback and never calls Close otherwise leaks its open stream.
        let released = match info.live_stream_id.as_deref() {
            Some(live_stream_id) => {
                self.close_live_stream_if_needed(live_stream_id, session_id)
                    .await
            }
            None => Ok(()),
        };

        // C# `MediaInfo = info.Item`, `Item = libraryItem`.
        let payload = playback_event_payload(
            &session,
            info.item_id,
            info.position_ticks,
            media_info.as_ref(),
            library_item.as_ref(),
            info.play_session_id.as_deref(),
            false,
        );
        let _ = self
            .event_manager
            .publish("PlaybackStopped", &payload)
            .await;
        self.raise(SessionEvent::PlaybackStopped);
        saved.and(released)
    }

    async fn close_if_needed(&self, session_id: &str) -> Result<(), ServiceError> {
        // C# `CloseIfNeededAsync`: the live stream the session plays
        // (`PlayState.LiveStreamId`) is released, then the session ends.
        let live_stream_id = self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .find(|s| s.id == session_id)
                    .and_then(|s| s.play_state.live_stream_id.clone())
            })
            .await?;
        let released = match live_stream_id.as_deref() {
            Some(live_stream_id) => {
                self.close_live_stream_if_needed(live_stream_id, session_id)
                    .await
            }
            None => Ok(()),
        };
        // The client reconnected during the release: the session is active again
        // (C# `CloseIfNeededAsync`'s `IsSessionActive`).
        if self
            .bus
            .as_ref()
            .is_some_and(|bus| bus.is_connected(session_id))
        {
            return released;
        }
        // Ended whatever the release returned: a session whose socket is gone
        // is not kept for it.
        self.end_session(session_id, true).await?;
        released
    }

    async fn report_session_ended(&self, session_id: &str) -> Result<(), ServiceError> {
        self.end_session(session_id, false).await
    }

    async fn send_general_command(
        &self,
        controlling_session_id: &str,
        session_id: &str,
        command: &GeneralCommand,
    ) -> Result<(), ServiceError> {
        let data = serde_json::to_string(command)
            .map_err(|e| ServiceError::backend(format!("serialize command: {e}")))?;
        self.send_to_controllable(
            controlling_session_id,
            session_id,
            SessionMessageType::GeneralCommand,
            &data,
        )
        .await
    }

    async fn send_message_command(
        &self,
        controlling_session_id: &str,
        session_id: &str,
        command: &MessageCommand,
    ) -> Result<(), ServiceError> {
        // C# builds a DisplayMessage GeneralCommand carrying the header/text.
        let mut arguments = std::collections::HashMap::new();
        if let Some(header) = &command.header {
            arguments.insert("Header".to_owned(), Some(header.clone()));
        }
        arguments.insert("Text".to_owned(), Some(command.text.clone()));
        if let Some(timeout) = command.timeout_ms {
            arguments.insert("TimeoutMs".to_owned(), Some(timeout.to_string()));
        }
        let general = GeneralCommand {
            name: GeneralCommandType::DisplayMessage,
            controlling_user_id: Uuid::nil(),
            arguments,
        };
        self.send_general_command(controlling_session_id, session_id, &general)
            .await
    }

    async fn send_play_command(
        &self,
        controlling_session_id: &str,
        session_id: &str,
        command: &PlayRequest,
    ) -> Result<(), ServiceError> {
        // C# `SendPlayCommand` rewrites the request before it reaches the wire —
        // clients receive a concrete `PlayNow`/`PlayNext`/`PlayLast` over
        // playable ids, never a container id or an unresolved
        // `PlayShuffle`/`PlayInstantMix`.
        let target = self.get_session_snapshot(session_id).await?;
        let translated = self
            .translate_play_request(controlling_session_id, &target, command)
            .await?;
        let data = serde_json::to_string(&translated)
            .map_err(|e| ServiceError::backend(format!("serialize command: {e}")))?;
        self.send_to_controllable(
            controlling_session_id,
            session_id,
            SessionMessageType::Play,
            &data,
        )
        .await
    }

    async fn send_playstate_command(
        &self,
        controlling_session_id: &str,
        session_id: &str,
        command: &PlaystateRequest,
    ) -> Result<(), ServiceError> {
        // C# stamps the controlling user (as a dashless "N"-format guid) so the
        // target can attribute the command.
        let mut command = command.clone();
        if !controlling_session_id.is_empty()
            && let Ok(controller) = self.get_session_snapshot(controlling_session_id).await
            && !controller.user_id.is_nil()
        {
            command.controlling_user_id = Some(controller.user_id.simple().to_string());
        }
        let data = serde_json::to_string(&command)
            .map_err(|e| ServiceError::backend(format!("serialize command: {e}")))?;
        self.send_to_controllable(
            controlling_session_id,
            session_id,
            SessionMessageType::Playstate,
            &data,
        )
        .await
    }

    async fn send_message_to_admin_sessions(
        &self,
        message_type: SessionMessageType,
        data: &str,
    ) -> Result<(), ServiceError> {
        self.send_message_to_sessions_with_permission(
            PermissionKind::IsAdministrator,
            message_type,
            data,
        )
        .await
    }

    async fn send_message_to_sessions_with_permission(
        &self,
        permission: PermissionKind,
        message_type: SessionMessageType,
        data: &str,
    ) -> Result<(), ServiceError> {
        // C# takes every user holding the permission, then the sessions holding
        // one. Only the users of a session that can receive decide who gets it,
        // so only theirs are read, from the policy cache: a scan pushes
        // RefreshProgress to administrators once a second per library (gl-1312).
        let mut ids = Vec::new();
        for id in self.receiving_user_ids().await? {
            if cached_permission(&self.db, &guid_to_db(id), permission).await? {
                ids.push(id);
            }
        }
        self.broadcast(message_type, data, |s| {
            ids.iter().any(|id| s.contains_user(*id))
        })
        .await
    }

    async fn send_message_to_user_sessions(
        &self,
        user_ids: &[Uuid],
        message_type: SessionMessageType,
        data: &str,
    ) -> Result<(), ServiceError> {
        self.broadcast(message_type, data, |s| {
            user_ids.iter().any(|id| s.contains_user(*id))
        })
        .await
    }

    /// A sink registered on the session bus for one of the user's sessions
    /// (the `/socket` handler's path): the delivery route `broadcast` uses, so
    /// a `false` here means a broadcast would reach nobody.
    async fn has_listener_for_user(&self, user_id: Uuid) -> bool {
        match self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .any(|s| s.contains_user(user_id) && self.has_live_controller(s))
            })
            .await
        {
            Ok(found) => found,
            Err(err) => {
                warn!(%err, "cannot read sessions for a listener check");
                false
            }
        }
    }

    async fn send_message_to_all_sessions(
        &self,
        message_type: SessionMessageType,
        data: &str,
    ) -> Result<(), ServiceError> {
        // Every session with a signed-in user (anonymous sockets have nothing
        // to refresh) — the target set of C# `SendMessageToSessions(Sessions, …)`
        // as the library/server notifiers use it.
        self.broadcast(message_type, data, |s| !s.user_id.is_nil())
            .await
    }

    async fn send_restart_required_notification(&self) -> Result<(), ServiceError> {
        self.broadcast(SessionMessageType::RestartRequired, "", |_| true)
            .await
    }

    async fn assert_can_control(
        &self,
        controlling_session_id: &str,
        session_id: &str,
    ) -> Result<(), ServiceError> {
        let target = self.get_session_snapshot(session_id).await?;
        if controlling_session_id.is_empty() {
            return Ok(());
        }
        let controller = self.get_session_snapshot(controlling_session_id).await?;
        // C# AssertCanControl: no administrator override. Public targets and
        // primary/additional users are always controllable by this caller.
        if controller.user_id.is_nil()
            || target.user_id.is_nil()
            || target.contains_user(controller.user_id)
        {
            return Ok(());
        }
        if let Some(user) = self.user_manager.get_user_by_id(controller.user_id).await?
            && cached_permission(
                &self.db,
                &user.id,
                PermissionKind::EnableRemoteControlOfOtherUsers,
            )
            .await?
        {
            return Ok(());
        }
        Err(ServiceError::Forbidden(
            "the current user cannot remote control other users".to_owned(),
        ))
    }

    async fn add_additional_user(
        &self,
        session_id: &str,
        user_id: Uuid,
    ) -> Result<(), ServiceError> {
        let not_found = || ServiceError::not_found(format!("session {session_id}"));
        let already = self
            .with_sessions(|sessions| {
                let session = sessions
                    .values()
                    .find(|s| s.id == session_id)
                    .ok_or_else(not_found)?;
                if session.user_id == user_id {
                    return Err(ServiceError::invalid_input(
                        "the requested user is already the primary user of the session",
                    ));
                }
                Ok(session.contains_user(user_id))
            })
            .await??;
        if already {
            return Ok(());
        }
        // `GetUserById(userId) ?? throw new ArgumentException(...)`, only for a
        // user not attached yet: one that does not exist is refused, never
        // attached as a nameless guest. A database read, so not under the lock.
        let user_name = self
            .user_manager
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| ServiceError::invalid_input("The requested user does not exist."))?
            .username;
        self.with_sessions_mut(None, |sessions| {
            let session = sessions
                .values_mut()
                .find(|s| s.id == session_id)
                .ok_or_else(not_found)?;
            if !session.contains_user(user_id) {
                session.additional_users.push(SessionUserInfo {
                    user_id,
                    user_name: Some(user_name),
                });
            }
            Ok(())
        })
        .await?
    }

    async fn remove_additional_user(
        &self,
        session_id: &str,
        user_id: Uuid,
    ) -> Result<(), ServiceError> {
        self.with_sessions_mut(None, |sessions| {
            let session = sessions
                .values_mut()
                .find(|s| s.id == session_id)
                .ok_or_else(|| ServiceError::not_found(format!("session {session_id}")))?;
            if session.user_id == user_id {
                return Err(ServiceError::invalid_input(
                    "the requested user is already the primary user of the session",
                ));
            }
            session.additional_users.retain(|u| u.user_id != user_id);
            Ok(())
        })
        .await?
    }

    async fn report_now_viewing_item(
        &self,
        session_id: &str,
        item_id: &str,
    ) -> Result<(), ServiceError> {
        let parsed = Uuid::parse_str(item_id)
            .map_err(|_| ServiceError::invalid_input(format!("invalid item id {item_id}")))?;
        // C# `NowViewingItem = GetItemInfo(_libraryManager.GetItemById(id), null)`:
        // an unknown item is `GetItemInfo`'s `ArgumentNullException`, a 400.
        let item = self
            .library_manager
            .get_item_by_id(parsed)
            .await?
            .ok_or_else(|| ServiceError::invalid_input(format!("item {item_id} not found")))?;
        let viewing = self.get_item_info(&item, None).await?.map(Arc::new);
        self.with_sessions_mut(None, |sessions| {
            let session = sessions
                .values_mut()
                .find(|s| s.id == session_id)
                .ok_or_else(|| ServiceError::not_found(format!("session {session_id}")))?;
            session.now_viewing_item = viewing;
            Ok(())
        })
        .await?
    }

    fn begin_draining(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
    }

    async fn authenticate_new_session(
        &self,
        request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        Box::pin(self.authenticate_internal(request, true)).await
    }

    async fn authenticate_direct(
        &self,
        request: &AuthenticationRequest,
    ) -> Result<AuthenticationResultData, ServiceError> {
        Box::pin(self.authenticate_internal(request, false)).await
    }

    async fn report_capabilities(
        &self,
        session_id: &str,
        capabilities: &ClientCapabilities,
    ) -> Result<(), ServiceError> {
        let device_id = self
            .with_sessions_mut(None, |sessions| {
                let session = sessions
                    .values_mut()
                    .find(|s| s.id == session_id)
                    .ok_or_else(|| ServiceError::not_found(format!("session {session_id}")))?;
                session.capabilities = capabilities.clone();
                Ok::<String, ServiceError>(session.device_id.clone())
            })
            .await??;
        // Upstream raises it before saving (`ReportCapabilities`,
        // `saveCapabilities: true`); a new session's inherited capabilities
        // take the `false` path in `upsert_session` and raise nothing.
        self.raise(SessionEvent::CapabilitiesChanged);
        // Persist through the device manager (C# `_deviceManager.SaveCapabilities`).
        self.device_manager
            .save_capabilities(&device_id, capabilities)
            .await
    }

    async fn report_transcoding_info(
        &self,
        device_id: &str,
        info: &TranscodingInfo,
    ) -> Result<(), ServiceError> {
        self.with_sessions_mut(None, |sessions| {
            set_device_transcoding_info(sessions, device_id, Some(info.clone()));
        })
        .await?;
        Ok(())
    }

    async fn clear_transcoding_info(&self, device_id: &str) -> Result<(), ServiceError> {
        self.with_sessions_mut(None, |sessions| {
            set_device_transcoding_info(sessions, device_id, None);
        })
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // the visibility filters plus the DTO assembly
    async fn get_sessions(
        &self,
        user_id: Uuid,
        device_id: Option<&str>,
        active_within_seconds: Option<i32>,
        controllable_user_to_check: Option<Uuid>,
        is_api_key: bool,
    ) -> Result<Vec<SessionInfoDto>, ServiceError> {
        let caller = if !is_api_key && !user_id.is_nil() {
            let Some(user) = self.user_manager.get_user_by_id(user_id).await? else {
                return Ok(Vec::new());
            };
            Some(user)
        } else {
            None
        };
        let (user_can_control_others, user_is_admin) = match &caller {
            Some(user) => (
                cached_permission(
                    &self.db,
                    &user.id,
                    PermissionKind::EnableRemoteControlOfOtherUsers,
                )
                .await?,
                cached_permission(&self.db, &user.id, PermissionKind::IsAdministrator).await?,
            ),
            None => (is_api_key, is_api_key),
        };
        let controllable_user_to_check = controllable_user_to_check.filter(|id| !id.is_nil());
        let shared_device_control = if let Some(id) = controllable_user_to_check {
            // A client asks for its own cast targets: the caller's row is the one to read.
            let caller_named = caller.as_ref().filter(|_| id == user_id);
            let Some(allowed) = self.shared_device_control_for(id, caller_named).await? else {
                return Ok(Vec::new());
            };
            allowed
        } else {
            true
        };

        let min_active = active_within_seconds
            .filter(|s| *s > 0)
            .map(|s| Utc::now() - chrono::Duration::seconds(i64::from(s)));

        let mut result = self
            .with_sessions(|sessions| {
                let mut result = Vec::new();
                for session in sessions.values() {
                    if let Some(want) = device_id
                        && !equals_ordinal_ignore_case(&session.device_id, want)
                    {
                        continue;
                    }

                    if controllable_user_to_check.is_some() {
                        if !self.session_supports_remote_control(session)
                            || (!shared_device_control && session.user_id.is_nil())
                        {
                            continue;
                        }
                        if !user_can_control_others
                            && !session.user_id.is_nil()
                            && !session.contains_user(user_id)
                        {
                            continue;
                        }
                    } else if !user_is_admin
                        && !session.user_id.is_nil()
                        && !session.contains_user(user_id)
                    {
                        // Non-admin: limit to own sessions.
                        continue;
                    }

                    if let Some(min) = min_active
                        && session.last_activity_date < min
                    {
                        continue;
                    }

                    let mut dto = self.to_dto(session);
                    if !user_is_admin && let Some(info) = dto.transcoding_info.as_mut() {
                        // Upstream zeroes the ACCELERATOR for non-admins and keeps the
                        // rest — a user still sees that their own stream is
                        // transcoding, and to what, just not what silicon the server
                        // owns. Dropping the whole object would hide more than
                        // Jellyfin does.
                        info.hardware_acceleration_type =
                            Some(ferrofin_model::entities::HardwareAccelerationType::none);
                    }
                    result.push((
                        dto,
                        (
                            session.now_playing_item.clone(),
                            session.now_viewing_item.clone(),
                        ),
                    ));
                }
                result
            })
            .await?; // the device reads and the item copies run unlocked

        if controllable_user_to_check.is_some() && !is_api_key {
            let Some(user) = &caller else {
                return Ok(Vec::new());
            };
            self.retain_accessible_session_devices(user, &mut result)
                .await?;
        }

        // C# `ToSessionInfoDto`: `NowPlayingItem = sessionInfo.NowPlayingItem`,
        // the item the playback reports named, built by the first listing and
        // kept by the session, and `NowViewingItem`, the one
        // `ReportNowViewingItem` built.
        let mut dtos: Vec<SessionInfoDto> = Vec::with_capacity(result.len());
        for (mut dto, (playing, viewing)) in result {
            if let Some(playing) = playing {
                dto.now_playing_item = self
                    .shown_now_playing_item(&playing)
                    .await
                    .as_deref()
                    .cloned();
            }
            dto.now_viewing_item = viewing.as_deref().cloned();
            dtos.push(dto);
        }

        // Newest activity first (C# `OrderByDescending(LastActivityDate)`).
        dtos.sort_by_key(|s| std::cmp::Reverse(s.last_activity_date));
        Ok(dtos)
    }

    async fn get_session_summaries(&self) -> Result<Vec<SessionSummary>, ServiceError> {
        self.with_sessions(|sessions| {
            sessions
                .values()
                .map(|session| SessionSummary {
                    user_id: session.user_id,
                    // The reported item, built or not; one whose build failed shows
                    // no item, as the listing does. An item whose build would fail
                    // shows here until a listing has tried it, where a build on the
                    // report would have shown none.
                    now_playing_item_id: session
                        .now_playing_item
                        .as_ref()
                        .filter(|item| !item.failed())
                        .map(|item| item.item_id()),
                    play_method: session.play_state.play_method,
                    is_transcoding: session.transcoding_info.is_some(),
                })
                .collect()
        })
        .await
    }

    async fn get_session_by_authentication_token(
        &self,
        token: &str,
        device_id: &str,
        remote_endpoint: &str,
    ) -> Result<SessionInfoDto, ServiceError> {
        let device = self
            .device_by_access_token(token)
            .await?
            .ok_or_else(|| ServiceError::unauthorized("invalid access token"))?;

        let user = if device.user_id.is_empty() {
            None
        } else {
            self.user_manager
                .get_user_by_id(parse_user_id(&device.user_id)?)
                .await?
        };

        let effective_device_id = if device_id.is_empty() {
            device.device_id.as_str()
        } else {
            device_id
        };
        let app_version = if device.app_version.is_empty() {
            "1"
        } else {
            device.app_version.as_str()
        };

        let (session, _, _) = self
            .upsert_session(
                &device.app_name,
                app_version,
                effective_device_id,
                &device.device_name,
                remote_endpoint,
                user.as_ref(),
            )
            .await?;
        Ok(self.to_dto(&session))
    }

    async fn logout(&self, access_token: &str) -> Result<(), ServiceError> {
        if access_token.is_empty() {
            return Err(ServiceError::invalid_input("accessToken is required"));
        }
        if let Some(device) = self.device_by_access_token(access_token).await? {
            self.logout_device(&device).await?;
        }
        Ok(())
    }

    async fn logout_device(&self, device: &DeviceEntity) -> Result<(), ServiceError> {
        self.device_manager.delete_device(device).await?;
        // End every session bound to the device (C# `Logout(Device)`).
        let ended: Vec<String> = self
            .with_sessions(|sessions| {
                sessions
                    .values()
                    .filter(|s| equals_ordinal_ignore_case(&s.device_id, &device.device_id))
                    .map(|s| s.id.clone())
                    .collect()
            })
            .await?;
        for id in ended {
            if let Err(err) = self.report_session_ended(&id).await {
                error!(session_id = %id, %err, "error reporting session ended");
            }
        }
        Ok(())
    }

    async fn revoke_user_tokens(
        &self,
        user_id: Uuid,
        current_access_token: &str,
    ) -> Result<(), ServiceError> {
        let devices = self
            .device_manager
            .get_devices(&DeviceQuery {
                user_id: Some(user_id),
                ..DeviceQuery::default()
            })
            .await?;
        for device in devices.items {
            if !equals_ordinal_ignore_case(&device.access_token, current_access_token) {
                self.logout_device(&device).await?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // the holder map, the row release and the close
    async fn close_live_stream_if_needed(
        &self,
        live_stream_id: &str,
        session_or_play_session_id: &str,
    ) -> Result<(), ServiceError> {
        // Port of `CloseLiveStreamIfNeededAsync`. A Live TV stream IS shared
        // between viewers (they all get the same `LiveStreamId`) and every
        // `OpenLiveStream` raised its consumer count;
        // `MediaSourceManager::close_live_stream` lowers it and drops the tuner
        // at zero. The holder map (see its field docs) decides whether this
        // release closes, in upstream's three cases:
        // - the caller's id holds the stream: that id and its partner are
        //   removed and the stream is closed, so the same viewer reporting under
        //   both its session id and its play-session id, or twice, closes once;
        // - the stream has holders but not this id (this viewer already
        //   released, or never held it): nothing is closed, so one release too
        //   many cannot take the channel from someone still watching;
        // - the stream has no holder entry at all (no start or progress report
        //   named it while open, or its last holder already released): it is closed
        //   (upstream's `else { liveStreamNeedsToBeClosed = true; }`). That frees
        //   the tuner of a client whose play-state reports omit the
        //   `LiveStreamId`; closing a stream that is already closed is a no-op.
        if live_stream_id.is_empty() {
            return Ok(());
        }
        let needs_close = {
            let key = stream_key(live_stream_id);
            let mut holders = self.active_live_stream_sessions.lock().await;
            if let Some(mappings) = holders.get_mut(&key) {
                let released = if let Some(partner) = mappings.remove(session_or_play_session_id) {
                    if !partner.is_empty() {
                        mappings.remove(&partner);
                    }
                    true
                } else {
                    debug!(
                        %live_stream_id,
                        session = %session_or_play_session_id,
                        "live stream not held by this session; releasing nothing"
                    );
                    false
                };
                if mappings.is_empty() {
                    holders.remove(&key);
                }
                released
            } else {
                debug!(
                    %live_stream_id,
                    session = %session_or_play_session_id,
                    "live stream has no registered holder; closing it"
                );
                true
            }
        };
        // On PostgreSQL the rows are the cluster-wide holder set: a viewer on
        // another pod is not in this process's map, so the release is applied
        // there too. Each registered viewer's release consumes one consumer
        // (one close call); an id that holds no row only closes when no viewer
        // remains. A database failure is returned rather than treated as a
        // successful release.
        let needs_close = if self.durable_sessions() {
            let key = stream_key(live_stream_id);
            let mut transaction = self.db.begin_row_write().await?;
            let released = cluster_sessions::release_live_stream_session(
                &mut transaction,
                &key,
                session_or_play_session_id,
                session_or_play_session_id,
            )
            .await?;
            transaction.commit().await.map_err(db_err)?;
            !released.removed.is_empty() || released.remaining == 0
        } else {
            needs_close
        };
        if !needs_close {
            return Ok(());
        }
        let Some(media_sources) = self.media_sources.as_ref() else {
            return Ok(());
        };
        // C# logs and swallows: a failed close must not fail the client's
        // playback-stopped report.
        if let Err(err) = media_sources.close_live_stream(live_stream_id).await {
            error!(%live_stream_id, %err, "error closing live stream");
        }
        self.forget_closed_live_streams().await;
        Ok(())
    }

    async fn session_socket_opened(
        &self,
        session_id: &str,
        token: u64,
    ) -> Result<(), ServiceError> {
        self.record_socket_opened(session_id, token).await
    }

    async fn session_socket_closed(
        &self,
        session_id: &str,
        token: u64,
    ) -> Result<(), ServiceError> {
        self.record_socket_closed(session_id, token).await
    }

    fn subscribe_session_events(&self) -> Option<tokio::sync::broadcast::Receiver<SessionEvent>> {
        Some(self.session_events.subscribe())
    }

    async fn has_active_playback(&self) -> Result<bool, ServiceError> {
        self.with_sessions(|sessions| sessions.values().any(|s| s.now_playing_item_id.is_some()))
            .await
    }

    async fn now_playing_library_item_id(
        &self,
        session_id: &str,
    ) -> Result<Option<Uuid>, ServiceError> {
        self.with_sessions(|sessions| {
            sessions
                .values()
                .find(|s| s.id == session_id)
                .and_then(|s| s.now_playing_item.as_deref())
                .filter(|item| item.row.is_some())
                .map(|item| item.report.item_id)
        })
        .await
    }
}

impl FerrofinSessionManager {
    /// Pairs a session id with its play-session id for `live_stream_id`.
    ///
    /// Port of `SessionManager.UpdateLiveStreamActiveSessionMappings`, called
    /// from playback start and progress: both directions are stored, so a later
    /// close under either id releases the viewer exactly once. A re-report with a
    /// new play-session id replaces the old pairing. On PostgreSQL the pairing
    /// is also a `FerrofinLiveStreamSessions` row, recorded even when this pod
    /// is not the one that opened the stream, so another pod's release sees it.
    async fn update_live_stream_session_mapping(
        &self,
        live_stream_id: &str,
        session_id: &str,
        play_session_id: Option<&str>,
    ) -> Result<(), ServiceError> {
        if live_stream_id.is_empty() || session_id.is_empty() {
            return Ok(());
        }
        // The local holder map drives this process's closes; only a stream
        // open here belongs in it.
        {
            let mut holders = self.active_live_stream_sessions.lock().await;
            if self.live_stream_is_open(live_stream_id).await {
                let mappings = holders.entry(stream_key(live_stream_id)).or_default();
                match play_session_id.filter(|id| !id.is_empty()) {
                    Some(play_session_id) => {
                        if mappings.get(session_id).map(String::as_str) != Some(play_session_id) {
                            if let Some(stale) =
                                mappings.insert(session_id.to_owned(), play_session_id.to_owned())
                                && !stale.is_empty()
                            {
                                mappings.remove(&stale);
                            }
                            mappings.insert(play_session_id.to_owned(), session_id.to_owned());
                        }
                    }
                    // No play session yet: the session alone holds the stream.
                    None => {
                        mappings
                            .entry(session_id.to_owned())
                            .or_insert_with(String::new);
                    }
                }
            }
        }
        // On PostgreSQL the pairing is cluster-wide: record it even when this
        // pod does not hold the stream's open state, so a release on any pod
        // sees the viewer.
        if self.durable_sessions() {
            let key = stream_key(live_stream_id);
            let play_session_id = play_session_id.unwrap_or_default();
            let mut transaction = self.db.begin_row_write().await?;
            cluster_sessions::add_live_stream_session(
                &mut transaction,
                &key,
                session_id,
                play_session_id,
            )
            .await?;
            transaction.commit().await.map_err(db_err)?;
        }
        Ok(())
    }

    /// Whether the server has the live stream `id` open.
    async fn live_stream_is_open(&self, id: &str) -> bool {
        match &self.media_sources {
            Some(sources) => sources.get_live_stream(id).await.is_ok(),
            None => false,
        }
    }

    /// Drops the holders of every live stream that is no longer open. Run after
    /// a release closes a stream, and every minute for the streams closed
    /// without one (`POST /LiveStreams/Close` goes straight to the media-source
    /// manager).
    async fn forget_closed_live_streams(&self) {
        let mut holders = self.active_live_stream_sessions.lock().await;
        let ids: Vec<String> = holders.keys().cloned().collect();
        for id in ids {
            if !self.live_stream_is_open(&id).await {
                holders.remove(&id);
            }
        }
    }

    /// Admits one more session for `user` under their `MaxActiveSessions`
    /// policy, returning the guard the caller must hold until that session
    /// actually exists.
    ///
    /// The decision and the session creation that satisfies it are ONE
    /// operation: the count here reads the live session pool, but the session
    /// being counted for is not inserted until `upsert_session`, several awaits
    /// later. Holding `session_limit_gate` across that span is what makes
    /// "count, then take the slot" atomic — without it every login in a
    /// concurrent burst reads the same pre-burst count and all of them are
    /// admitted (measured over real HTTP: 23 of 24 for a cap of 1).
    ///
    /// A user with no limit (`0`, the default) takes no gate at all, so the
    /// ordinary login path is not serialized.
    async fn admit_session(
        &self,
        user: &UserEntity,
        user_uuid: Uuid,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>, ServiceError> {
        if user.max_active_sessions < 1 {
            return Ok(None);
        }
        let gate = self.session_limit_gate.lock().await;
        let active = self
            .with_sessions(|sessions| sessions.values().filter(|s| s.user_id == user_uuid).count())
            .await?;
        if i64::try_from(active).unwrap_or(i64::MAX) >= user.max_active_sessions {
            tracing::warn!(
                username = %user.username,
                user_id = %user.id,
                reason = "max_sessions",
                "login failed"
            );
            return Err(ServiceError::Forbidden(
                "user is at their maximum number of sessions".to_owned(),
            ));
        }
        Ok(Some(gate))
    }

    /// Shared authenticate path (C# `AuthenticateNewSessionInternal`).
    #[allow(clippy::too_many_lines)] // C#'s AuthenticateNewSessionInternal and GetAuthorizationToken in one
    async fn authenticate_internal(
        &self,
        request: &AuthenticationRequest,
        enforce_password: bool,
    ) -> Result<AuthenticationResultData, ServiceError> {
        // Step 2 of the HA drain: no new session is admitted while the pod
        // winds down. Existing sessions keep their tokens and continue; only a
        // new authentication is refused, with the `Retry-After` a client
        // should honour.
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return Err(ServiceError::busy("server is shutting down", 5));
        }
        let app = require(request.app.as_deref(), "app")?;
        let device_id = require(request.device_id.as_deref(), "deviceId")?;
        let device_name = require(request.device_name.as_deref(), "deviceName")?;
        let app_version = require(request.app_version.as_deref(), "appVersion")?;
        let remote_endpoint = request.remote_endpoint.as_deref().unwrap_or("");

        // Resolve the user by id, then by name, then (when enforcing) by password.
        let mut user = if let Some(id) = request.user_id {
            self.user_manager.get_user_by_id(id).await?
        } else {
            None
        };
        if let (None, Some(name)) = (&user, request.username.as_deref()) {
            user = self.user_manager.get_user_by_name(name).await?;
        }
        if enforce_password {
            user = self
                .user_manager
                .authenticate_user(
                    request.username.as_deref().unwrap_or(""),
                    request.password.as_ref().map_or("", Secret::expose),
                    remote_endpoint,
                    true,
                )
                .await?;
        }
        let user = user.ok_or_else(|| {
            ServiceError::unauthorized(crate::user_manager::INVALID_CREDENTIALS_MESSAGE)
        })?;

        if !self
            .device_manager
            .can_access_device(&user, device_id)
            .await?
        {
            tracing::warn!(
                username = %user.username,
                user_id = %user.id,
                device_id,
                reason = "device",
                "login failed"
            );
            return Err(ServiceError::Forbidden(
                "user is not allowed access from this device".to_owned(),
            ));
        }

        // Enforce the per-user max active sessions (C# check). The returned
        // guard is bound for the rest of the call — see `admit_session`.
        let user_uuid = parse_user_id(&user.id)?;
        let _limit_gate = self.admit_session(&user, user_uuid).await?;

        // C# builds `User = _userManager.GetUserDto(user, …)` from the user it
        // authenticated, after `LogSessionActivity`. Ferrofin's DTO reads the
        // database where upstream's reads memory, so it is built before
        // anything is minted: a read error leaves no token, session or
        // `AuthenticationSucceeded` behind. The session's activity stamp skips
        // a password sign-in (`authenticate_user` has just stamped the user),
        // and Quick Connect, the direct path, rebuilds `User` at its exchange.
        let user_dto = self.user_manager.get_user_dto(&user, None).await?;

        // Mint a fresh access token: log out existing device rows for this
        // user/device, then create a new device (C# `GetAuthorizationToken`).
        let existing = self
            .device_manager
            .get_devices(&DeviceQuery {
                device_id: Some(device_id.to_owned()),
                user_id: Some(user_uuid),
                ..DeviceQuery::default()
            })
            .await?;
        for device in existing.items {
            if let Err(err) = self.logout_device(&device).await {
                error!(%err, "error logging out existing session");
            }
        }
        // C# `new Device(…)`: one instant in all three dates, `IsActive` unset.
        let now = Utc::now();
        let new_device = DeviceEntity {
            id: 0,
            access_token: Uuid::new_v4().simple().to_string(),
            app_name: app.to_owned(),
            app_version: app_version.to_owned(),
            date_created: now,
            date_last_activity: now,
            date_modified: now,
            device_id: device_id.to_owned(),
            device_name: device_name.to_owned(),
            is_active: false,
            user_id: user.id.clone(),
        };
        let created = self.device_manager.create_device(&new_device).await?;

        let (session, _, _) = self
            .upsert_session(
                app,
                app_version,
                device_id,
                device_name,
                remote_endpoint,
                Some(&user),
            )
            .await?;
        let mut dto = self.to_dto(&session);
        dto.server_id = Some(self.server_id.clone());
        // The caller adds `ServerId` to make the `AuthenticationResult`; the
        // freshly minted token (persisted on the created `Device` row) is
        // returned so the caller can echo it back to the client.
        let access_token = Secret::from(created.access_token);

        // C# `AuthenticateNewSessionInternal` publishes
        // `AuthenticationResultEventArgs` — which carries the SessionInfo —
        // *after* the awaited `LogSessionActivity` that raised `SessionStarted`.
        // The payload is the same SessionInfoDto JSON `SessionStarted` uses, so
        // the `AuthenticationSucceededLogger` port can read the user name and
        // the remote endpoint out of it.
        let _ = self
            .event_manager
            .publish(
                "AuthenticationSucceeded",
                &serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_owned()),
            )
            .await;
        Ok(AuthenticationResultData {
            user: user_dto,
            session: dto,
            access_token,
        })
    }

    /// Resolves the device row bearing a session access token.
    ///
    /// The injected [`DeviceManager`] trait's [`DeviceQuery`] carries no token
    /// filter (it exposes only device-id/user-id), so this reads the `Devices`
    /// table directly through the `db` handle — the same escape hatch the rest
    /// of the crate uses for reads the trait surface omits. Returns `None` when
    /// no device matches.
    async fn device_by_access_token(
        &self,
        token: &str,
    ) -> Result<Option<DeviceEntity>, ServiceError> {
        sql::query_as::<DeviceEntity>(
            r#"SELECT * FROM "Devices" WHERE "AccessToken" = ?1 ORDER BY "Id" LIMIT 1"#,
        )
        .bind(token)
        .fetch_optional(self.db.pool())
        .await
        .map_err(db_err)
    }
}

/// Replaces process-clock timestamps with the transaction's database clock:
/// deadlines and activity stamps are database facts (I2, HA-15).
fn normalize_record_times(
    record: &mut SessionRecord,
    old: Option<&SessionRecord>,
    pending_idle_window_ms: Option<i64>,
    db_now: i64,
) {
    let min = rows::dotnet_min_ms();
    match old {
        None => {
            record.last_activity_at_ms = db_now;
            record.heartbeat_at_ms = db_now;
            record.expires_at_ms =
                db_now + pending_idle_window_ms.unwrap_or(DEFAULT_IDLE_SESSION_WINDOW_MS);
            if record.last_playback_check_in_at_ms != min {
                record.last_playback_check_in_at_ms = db_now;
            }
            if record.last_paused_at_ms.is_some() {
                record.last_paused_at_ms = Some(db_now);
            }
        }
        Some(old) => {
            if let Some(window) = pending_idle_window_ms {
                record.last_activity_at_ms = db_now;
                record.heartbeat_at_ms = db_now;
                record.expires_at_ms = db_now + window;
            } else {
                if record.last_activity_at_ms != old.last_activity_at_ms {
                    record.last_activity_at_ms = db_now;
                }
                if record.heartbeat_at_ms != old.heartbeat_at_ms {
                    record.heartbeat_at_ms = db_now;
                }
                if record.expires_at_ms != old.expires_at_ms {
                    record.expires_at_ms = old.expires_at_ms;
                }
            }
            if record.last_playback_check_in_at_ms != old.last_playback_check_in_at_ms {
                record.last_playback_check_in_at_ms = if record.last_playback_check_in_at_ms == min
                {
                    min
                } else {
                    db_now
                };
            }
            if record.last_paused_at_ms != old.last_paused_at_ms {
                record.last_paused_at_ms = record.last_paused_at_ms.map(|_| db_now);
            }
        }
    }
}

/// Requires an optional string argument to be present and non-empty.
fn require<'a>(value: Option<&'a str>, name: &str) -> Result<&'a str, ServiceError> {
    match value {
        Some(v) if !v.is_empty() => Ok(v),
        _ => Err(ServiceError::invalid_input(format!("{name} is required"))),
    }
}

/// Parses the hyphenated `UserEntity::id` string into a [`Uuid`].
///
/// The nil GUID is *meaningful* in this module — it is C# `Guid.Empty`, a session
/// with no signed-in user — so a malformed stored id must not degrade to it.
/// Doing so would silently record playstate against the empty user (losing the
/// real user's resume position), count another session's active sessions, or
/// treat a userless session as the admin. A corrupt row is an error instead.
fn parse_user_id(id: &str) -> Result<Uuid, ServiceError> {
    Uuid::parse_str(id)
        .map_err(|_| ServiceError::Backend("stored user id is not a guid".to_owned()))
}

/// Maps the in-memory session state to the wire [`SessionInfoDto`]
/// (C# `ToSessionInfoDto`), less the liveness fields (`IsActive`,
/// `SupportsRemoteControl`), which need the bus:
/// [`FerrofinSessionManager::to_dto`] sets them.
fn session_info_to_dto(session: &SessionInfo) -> SessionInfoDto {
    SessionInfoDto {
        additional_users: Some(session.additional_users.clone()),
        remote_end_point: session.remote_end_point.clone(),
        playable_media_types: session.capabilities.playable_media_types.clone(),
        id: Some(session.id.clone()),
        user_id: session.user_id,
        user_name: session.user_name.clone(),
        client: session.client.clone(),
        last_activity_date: session.last_activity_date,
        last_playback_check_in: session.last_playback_check_in,
        last_paused_date: session.last_paused_date,
        device_name: session.device_name.clone(),
        device_id: Some(session.device_id.clone()),
        application_version: session.application_version.clone(),
        transcoding_info: session.transcoding_info.clone(),
        supports_media_control: session.capabilities.supports_media_control,
        has_custom_device_name: session.has_custom_device_name,
        server_id: session.server_id.clone(),
        supported_commands: session.capabilities.supported_commands.clone(),
        // Jellyfin always emits these: a Capabilities object, a default PlayState, and the
        // (empty) now-playing queue. v12.4's `SessionInfoDto` has no `NowPlayingQueueFullItems`.
        capabilities: Some(crate::device_manager::client_capabilities_to_dto(
            &session.capabilities,
        )),
        play_state: Some(session.play_state.clone()),
        now_playing_queue: Some(session.now_playing_queue.clone()),
        playlist_item_id: session.playlist_item_id.clone(),
        user_primary_image_tag: session.user_primary_image_tag.clone(),
        ..SessionInfoDto::default()
    }
}

/// The now-playing and now-viewing items a listed session shows, copied out
/// of the pool so they are built and copied after its lock is released.
type SessionItems = (Option<Arc<NowPlayingItem>>, Option<Arc<BaseItemDto>>);

/// C# `ReportTranscodingInfo(deviceId, info)`, which `ClearTranscodingInfo`
/// calls with `null`: the first of `Sessions`, ordered by `LastActivityDate`
/// descending, on the device takes `info`, so with two users signed in on one
/// device it is the one active last.
fn set_device_transcoding_info(
    sessions: &mut HashMap<String, SessionInfo>,
    device_id: &str,
    info: Option<TranscodingInfo>,
) {
    if let Some(session) = sessions
        .values_mut()
        .filter(|s| equals_ordinal_ignore_case(&s.device_id, device_id))
        .max_by_key(|s| s.last_activity_date)
    {
        session.transcoding_info = info;
    }
}

/// Serializes the `{ MessageType, MessageId, Data }` envelope for a WebSocket
/// push. `data` is embedded as raw JSON when it parses as such, else as a JSON
/// string (so an empty `data` becomes `""`).
fn envelope_text(message_type: SessionMessageType, data: &str) -> Result<String, ServiceError> {
    let data_value = if data.is_empty() {
        serde_json::Value::String(String::new())
    } else {
        serde_json::from_str(data).unwrap_or_else(|_| serde_json::Value::String(data.to_owned()))
    };
    let envelope = OutboundMessage {
        message_type,
        // Jellyfin's guid spelling (`JsonGuidConverter`: 32 hex digits). The
        // Kotlin SDK's `UUIDSerializer` reads exactly that form; what crashed
        // Android clients historically was a MISSING `MessageId`, not its spelling.
        message_id: Uuid::new_v4().simple().to_string(),
        data: data_value,
        _marker: std::marker::PhantomData,
    };
    serde_json::to_string(&envelope)
        .map_err(|e| ServiceError::backend(format!("serialize message: {e}")))
}

/// The JSON payload for a playback event. The user name, device name and
/// client stand for `PlaybackProgressEventArgs`' `Users`, `DeviceName` and
/// `ClientName`, `MediaInfo` ([`playback_media_info`],
/// [`reported_media_info`]) for its `MediaInfo`, the item the report names or
/// carries, and `Item` ([`playback_library_item`], `null` for an item the
/// library does not have) for its `Item`: the playback activity loggers read
/// the user and device names and the items ([`crate::playback_activity`]).
/// `PlaySessionId` and `IsAutomated` are named as in `PlaybackProgressEventArgs`,
/// and the transcode keep-alive reads them. Plugins receive every member, as
/// upstream's event consumers do.
fn playback_event_payload(
    session: &PlaybackSession,
    item_id: Uuid,
    position_ticks: Option<i64>,
    media_info: Option<&serde_json::Value>,
    library_item: Option<&serde_json::Value>,
    play_session_id: Option<&str>,
    is_automated: bool,
) -> String {
    serde_json::json!({
        "SessionId": session.id,
        "UserId": session.user_id,
        "UserName": session.user_name,
        "DeviceName": session.device_name,
        "ClientName": session.client,
        "ItemId": item_id,
        "PositionTicks": position_ticks,
        "MediaInfo": media_info,
        "Item": library_item,
        "PlaySessionId": play_session_id,
        "IsAutomated": is_automated,
    })
    .to_string()
}

/// A playback event's `MediaInfo`, from the row the report read: the
/// `BaseItemDto` fields upstream's `PlaybackStartLogger` and
/// `PlaybackStopLogger` read from `eventArgs.MediaInfo`, and its `ExtraType`,
/// so the loggers read no row of their own.
fn playback_media_info(row: &BaseItemEntity) -> serde_json::Value {
    serde_json::json!({
        "Name": row.name,
        "SeriesName": row.series_name,
        "Artists": crate::dto_service::split_multi(row.artists.as_deref()),
        "MediaType": row.media_type,
        "ExtraType": row.extra_type.and_then(crate::dto_service::extra_type_from_disc),
    })
}

/// A playback event's `MediaInfo` for the `Item` a report carried, as sent:
/// the members of [`playback_media_info`].
fn reported_media_info(item: &BaseItemDto) -> serde_json::Value {
    serde_json::json!({
        "Name": item.name,
        "SeriesName": item.series_name,
        "Artists": item.artists.as_deref().unwrap_or_default(),
        "MediaType": item.media_type,
        "ExtraType": item.extra_type,
    })
}

/// A playback event's `Item`, the library item (C# `eventArgs.Item`): the
/// members the activity loggers read, its id for the entry's `ItemId` and its
/// `ExtraType` for `IsThemeMedia`.
fn playback_library_item(row: &BaseItemEntity) -> serde_json::Value {
    serde_json::json!({
        "Id": Uuid::parse_str(&row.id).ok(),
        "ExtraType": row.extra_type.and_then(crate::dto_service::extra_type_from_disc),
    })
}

mod rows;

#[cfg(test)]
mod tests;
