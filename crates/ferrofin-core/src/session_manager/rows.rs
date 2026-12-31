//! Conversion between the in-memory [`SessionInfo`] and its
//! `FerrofinSessions` row.
//!
//! The row is the cross-pod form of the session
//! (`docs/investigations/postgres-ha-state-design.md`, section 4.2): the JSON
//! columns hold the exact DTO JSON, and the millisecond columns hold instants
//! compared as numbers. Two things do not round-trip through JSON because they
//! are process-local caches, not state: the library row a now-playing item was
//! built from, and the once-built DTO. A manager keeps them when it refreshes a
//! row it already had ([`SessionInfo::merge_record`]); a pod that never saw the
//! report rebuilds the shown item from the persisted projection.

use chrono::{DateTime, Utc};
use ferrofin_db::cluster_sessions::SessionRecord;
use ferrofin_db::store::opt_guid_to_db;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::json::datetime::dotnet_min;
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use super::{NowPlaying, NowPlayingItem, SessionInfo};

/// A millisecond instant back as a `DateTime`; an unrepresentable one is
/// .NET's `DateTime.MinValue`, as the in-memory table uses for "never".
fn ms_to_date(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_else(dotnet_min)
}

fn date_to_ms(date: DateTime<Utc>) -> i64 {
    date.timestamp_millis()
}

/// The millisecond value of .NET's `DateTime.MinValue`, the sentinel for a
/// never-stamped playback check-in.
pub(super) fn dotnet_min_ms() -> i64 {
    date_to_ms(dotnet_min())
}

/// Serializes a value for a JSON column; a value that cannot serialize is
/// stored as `"null"` rather than failing the session write, with a warning so
/// the corruption is not silent.
fn to_json<T: Serialize>(value: &T) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(error) => {
            warn!(%error, "session JSON column failed to serialize");
            "null".to_owned()
        }
    }
}

/// Reads a JSON column, `T::default()` when it is absent or unreadable, with a
/// warning when a stored value cannot be parsed.
fn from_json<T: for<'de> Deserialize<'de> + Default>(text: Option<&str>) -> T {
    let Some(text) = text else {
        return T::default();
    };
    match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            warn!(%error, "session JSON column failed to parse");
            T::default()
        }
    }
}

/// The now-playing item as the table stores it: what the report named and the
/// item it carried, without the library row or the built DTO.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct NowPlayingJson {
    item_id: Uuid,
    media_source_id: Option<String>,
    live_stream_id: Option<String>,
    reported: Option<BaseItemDto>,
}

impl NowPlayingItem {
    fn to_json(&self) -> String {
        to_json(&NowPlayingJson {
            item_id: self.report.item_id,
            media_source_id: self.report.media_source_id.clone(),
            live_stream_id: self.report.live_stream_id.clone(),
            reported: self.reported.as_deref().cloned(),
        })
    }

    fn from_json(text: &str) -> Option<std::sync::Arc<Self>> {
        let parsed: NowPlayingJson = serde_json::from_str(text).ok()?;
        Some(std::sync::Arc::new(Self {
            report: NowPlaying {
                item_id: parsed.item_id,
                media_source_id: parsed.media_source_id,
                live_stream_id: parsed.live_stream_id,
            },
            row: None,
            reported: parsed.reported.map(std::sync::Arc::new),
            built: tokio::sync::OnceCell::new(),
        }))
    }
}

impl SessionInfo {
    /// The session as its row. `session_key` is the pool key (the row's unique
    /// key), not stored on the session itself.
    pub(super) fn to_record(&self, session_key: &str) -> SessionRecord {
        SessionRecord {
            id: self.id.clone(),
            session_key: session_key.to_owned(),
            user_id: opt_guid_to_db(Some(self.user_id).filter(|id| !id.is_nil())),
            user_name: self.user_name.clone(),
            client: self.client.clone(),
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            application_version: self.application_version.clone(),
            remote_end_point: self.remote_end_point.clone(),
            server_id: self.server_id.clone(),
            owner_instance_id: self.owner_instance_id.clone(),
            owner_expires_at_ms: self.owner_expires_at_ms,
            socket_count: self.socket_count,
            capabilities: to_json(&self.capabilities),
            play_state: to_json(&self.play_state),
            now_playing_item_id: opt_guid_to_db(self.now_playing_item_id),
            now_playing_item: self
                .now_playing_item
                .as_deref()
                .map(NowPlayingItem::to_json),
            now_viewing_item: self.now_viewing_item.as_deref().map(to_json),
            playlist_item_id: self.playlist_item_id.clone(),
            now_playing_queue: to_json(&self.now_playing_queue),
            transcoding_info: self.transcoding_info.as_ref().map(to_json),
            additional_users: to_json(&self.additional_users),
            user_primary_image_tag: self.user_primary_image_tag.clone(),
            has_custom_device_name: i64::from(self.has_custom_device_name),
            is_playing: i64::from(self.now_playing_item_id.is_some()),
            last_activity_at_ms: date_to_ms(self.last_activity_date),
            last_playback_check_in_at_ms: date_to_ms(self.last_playback_check_in),
            last_playback_check_in_position_ticks: self.last_playback_check_in_position_ticks,
            last_paused_at_ms: self.last_paused_date.map(date_to_ms),
            heartbeat_at_ms: self.heartbeat_at_ms,
            expires_at_ms: self.expires_at_ms,
            row_version: self.row_version,
        }
    }

    /// The session a row holds.
    pub(super) fn from_record(record: &SessionRecord) -> Self {
        Self {
            id: record.id.clone(),
            user_id: record
                .user_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok())
                .unwrap_or(Uuid::nil()),
            user_name: record.user_name.clone(),
            client: record.client.clone(),
            device_id: record.device_id.clone(),
            device_name: record.device_name.clone(),
            application_version: record.application_version.clone(),
            remote_end_point: record.remote_end_point.clone(),
            server_id: record.server_id.clone(),
            has_custom_device_name: record.has_custom_device_name != 0,
            last_activity_date: ms_to_date(record.last_activity_at_ms),
            last_playback_check_in: ms_to_date(record.last_playback_check_in_at_ms),
            last_playback_check_in_position_ticks: record.last_playback_check_in_position_ticks,
            last_paused_date: record.last_paused_at_ms.map(ms_to_date),
            now_playing_item_id: record
                .now_playing_item_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok()),
            now_playing_item: record
                .now_playing_item
                .as_deref()
                .and_then(NowPlayingItem::from_json),
            play_state: from_json(Some(&record.play_state)),
            playlist_item_id: record.playlist_item_id.clone(),
            now_playing_queue: from_json(Some(&record.now_playing_queue)),
            now_viewing_item: record
                .now_viewing_item
                .as_deref()
                .and_then(|text| serde_json::from_str::<BaseItemDto>(text).ok())
                .map(std::sync::Arc::new),
            user_primary_image_tag: record.user_primary_image_tag.clone(),
            additional_users: from_json(Some(&record.additional_users)),
            capabilities: from_json(Some(&record.capabilities)),
            transcoding_info: record
                .transcoding_info
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok()),
            automatic_progress: None,
            row_version: record.row_version,
            owner_instance_id: record.owner_instance_id.clone(),
            owner_expires_at_ms: record.owner_expires_at_ms,
            socket_count: record.socket_count,
            expires_at_ms: record.expires_at_ms,
            heartbeat_at_ms: record.heartbeat_at_ms,
            pending_idle_window_ms: None,
        }
    }

    /// Takes the row's state, keeping the process-local caches (the library
    /// row, the built DTO, automatic progress and the reported position) when
    /// the row still shows the same item. A row that moved to another item
    /// drops them.
    pub(super) fn merge_record(&mut self, record: &SessionRecord) {
        let item_id = self.now_playing_item_id;
        let rich = self.now_playing_item.clone();
        let old_report = rich.as_ref().map(|item| item.report.clone());
        let progress = self.automatic_progress.clone();
        let check_in_position = self.last_playback_check_in_position_ticks;
        *self = Self::from_record(record);
        if self.now_playing_item_id == item_id {
            let same_report = old_report.as_ref().is_some_and(|report| {
                self.now_playing_item
                    .as_ref()
                    .is_some_and(|new| &new.report == report)
            });
            if same_report {
                if let Some(rich) = rich {
                    let same_reported = serde_json::to_value(&rich.reported).ok()
                        == serde_json::to_value(
                            self.now_playing_item
                                .as_ref()
                                .and_then(|item| item.reported.clone()),
                        )
                        .ok();
                    if same_reported {
                        self.now_playing_item = Some(rich);
                    }
                }
                self.automatic_progress = progress;
                self.last_playback_check_in_position_ticks = check_in_position;
            }
        }
    }

    /// Copies the database clock's stored instants, owner fields and version
    /// back into the in-memory session after a row was written.
    pub(super) fn apply_stored(&mut self, record: &SessionRecord) {
        self.id.clone_from(&record.id);
        self.row_version = record.row_version;
        self.owner_instance_id.clone_from(&record.owner_instance_id);
        self.owner_expires_at_ms = record.owner_expires_at_ms;
        self.socket_count = record.socket_count;
        self.last_activity_date = ms_to_date(record.last_activity_at_ms);
        self.last_playback_check_in = ms_to_date(record.last_playback_check_in_at_ms);
        self.last_playback_check_in_position_ticks = record.last_playback_check_in_position_ticks;
        self.last_paused_date = record.last_paused_at_ms.map(ms_to_date);
        self.heartbeat_at_ms = record.heartbeat_at_ms;
        self.expires_at_ms = record.expires_at_ms;
        self.pending_idle_window_ms = None;
    }
}
