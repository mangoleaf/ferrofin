//! The HA session tables' SQL: the live session pool and the live-stream
//! consumers.
//!
//! The tables are created by migration `0068_cluster_sessions.sql`; the runtime
//! that drives them lives in `ferrofin-core`'s session manager
//! (`docs/investigations/postgres-ha-state-design.md`, sections 4.2 and 4.3).
//! Everything here runs through [`crate::sql`] so the same statements run on
//! SQLite and PostgreSQL, and every deadline is compared with the database
//! clock ([`crate::dialect::now_ms`]), never a process clock: a deadline written
//! by one pod is valid on every pod (HA-15).
//!
//! On SQLite the tables exist and the functions work, but the server keeps its
//! single-process session maps; the single process keeps its in-process
//! behaviour.

use crate::dialect::now_ms_sql;
use crate::sql::{self, Backend, Conn};
use crate::{Database, DbError, Result};

macro_rules! session_columns {
    () => {
        r#""Id", "SessionKey", "UserId", "UserName", "Client", "DeviceId",
    "DeviceName", "ApplicationVersion", "RemoteEndPoint", "ServerId", "OwnerInstanceId",
    "OwnerExpiresAtMs", "SocketCount", "Capabilities", "PlayState", "NowPlayingItemId",
    "NowPlayingItem", "NowViewingItem", "PlaylistItemId", "NowPlayingQueue", "TranscodingInfo",
    "AdditionalUsers", "UserPrimaryImageTag", "HasCustomDeviceName", "IsPlaying",
    "LastActivityAtMs", "LastPlaybackCheckInAtMs", "LastPlaybackCheckInPositionTicks",
    "LastPausedAtMs", "HeartbeatAtMs", "ExpiresAtMs", "RowVersion""#
    };
}

/// One row of `FerrofinSessions`: a live session as the database holds it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct SessionRecord {
    /// `md5(SessionKey)`, the session id the code derives.
    pub id: String,
    /// The ordinal-ignore-case key (`app + deviceId + userId`), one casing.
    pub session_key: String,
    /// The signed-in user, in Jellyfin's stored GUID form; `None` = no user.
    pub user_id: Option<String>,
    /// The user's name at the last touch.
    pub user_name: Option<String>,
    /// The client application name.
    pub client: Option<String>,
    /// The device id from the request headers.
    pub device_id: String,
    /// The device's display name.
    pub device_name: Option<String>,
    /// The client application version.
    pub application_version: Option<String>,
    /// The request's remote address.
    pub remote_end_point: Option<String>,
    /// This server's stable id.
    pub server_id: Option<String>,
    /// The pod holding the live socket(s).
    pub owner_instance_id: Option<String>,
    /// When that ownership lapses, in database milliseconds (0 = unowned).
    pub owner_expires_at_ms: i64,
    /// How many sockets the owner holds (0 = none).
    pub socket_count: i64,
    /// `ClientCapabilities` JSON.
    pub capabilities: String,
    /// `PlayerStateInfo` JSON.
    pub play_state: String,
    /// The item the session shows as playing, in Jellyfin's stored GUID form.
    pub now_playing_item_id: Option<String>,
    /// The now-playing item's persisted projection JSON.
    pub now_playing_item: Option<String>,
    /// `NowViewingItem` (`BaseItemDto`) JSON.
    pub now_viewing_item: Option<String>,
    /// The playlist item id of the last report.
    pub playlist_item_id: Option<String>,
    /// `NowPlayingQueue` (`QueueItem` array) JSON.
    pub now_playing_queue: String,
    /// `TranscodingInfo` JSON.
    pub transcoding_info: Option<String>,
    /// Additional users (`SessionUserInfo` array) JSON.
    pub additional_users: String,
    /// The primary user's profile-image tag.
    pub user_primary_image_tag: Option<String>,
    /// Whether the device name was set by the user (0/1).
    pub has_custom_device_name: i64,
    /// Whether the session is playing something (0/1).
    pub is_playing: i64,
    /// The last request on the session, in database milliseconds.
    pub last_activity_at_ms: i64,
    /// The last playback report that checked in, in database milliseconds.
    pub last_playback_check_in_at_ms: i64,
    /// The position that check-in reported, if any.
    pub last_playback_check_in_position_ticks: Option<i64>,
    /// When playback was paused, in database milliseconds.
    pub last_paused_at_ms: Option<i64>,
    /// The owner's last heartbeat, in database milliseconds.
    pub heartbeat_at_ms: i64,
    /// When the session goes idle, in database milliseconds.
    pub expires_at_ms: i64,
    /// The optimistic-concurrency version, only ever increased.
    pub row_version: i64,
}

/// One row of `FerrofinLiveStreamSessions`: a session consuming a live stream.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct LiveStreamSessionRecord {
    /// The open live stream.
    pub live_stream_id: String,
    /// The session watching it.
    pub session_id: String,
    /// The play session id the client reports for it.
    pub play_session_id: String,
}

/// What releasing a viewer from a live stream did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedViewers {
    /// The pairings the release removed.
    pub removed: Vec<(String, String)>,
    /// How many pairings the stream still has afterwards.
    pub remaining: i64,
}

/// The database clock in epoch milliseconds, for deadlines written to a row.
///
/// # Errors
/// A database error.
pub async fn database_now_ms(conn: &mut Conn<'_>) -> Result<i64> {
    const SQL: &str = concat!("SELECT ", now_ms_sql!());
    sql::query_scalar::<i64>(SQL)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Inserts a session, or updates the row with the same `SessionKey` and
/// returns it with its version bumped.
///
/// # Errors
/// A database error.
pub async fn upsert(conn: &mut Conn<'_>, record: &SessionRecord) -> Result<SessionRecord> {
    const SQL: &str = concat!(
        r#"INSERT INTO "FerrofinSessions" ("#,
        session_columns!(),
        r#") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
               ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)
           ON CONFLICT ("SessionKey") DO UPDATE SET
               "UserId" = excluded."UserId",
               "UserName" = excluded."UserName",
               "Client" = excluded."Client",
               "DeviceId" = excluded."DeviceId",
               "DeviceName" = excluded."DeviceName",
               "ApplicationVersion" = excluded."ApplicationVersion",
               "RemoteEndPoint" = excluded."RemoteEndPoint",
               "ServerId" = excluded."ServerId",
               "OwnerInstanceId" = excluded."OwnerInstanceId",
               "OwnerExpiresAtMs" = excluded."OwnerExpiresAtMs",
               "SocketCount" = excluded."SocketCount",
               "Capabilities" = excluded."Capabilities",
               "PlayState" = excluded."PlayState",
               "NowPlayingItemId" = excluded."NowPlayingItemId",
               "NowPlayingItem" = excluded."NowPlayingItem",
               "NowViewingItem" = excluded."NowViewingItem",
               "PlaylistItemId" = excluded."PlaylistItemId",
               "NowPlayingQueue" = excluded."NowPlayingQueue",
               "TranscodingInfo" = excluded."TranscodingInfo",
               "AdditionalUsers" = excluded."AdditionalUsers",
               "UserPrimaryImageTag" = excluded."UserPrimaryImageTag",
               "HasCustomDeviceName" = excluded."HasCustomDeviceName",
               "IsPlaying" = excluded."IsPlaying",
               "LastActivityAtMs" = excluded."LastActivityAtMs",
               "LastPlaybackCheckInAtMs" = excluded."LastPlaybackCheckInAtMs",
               "LastPlaybackCheckInPositionTicks" = excluded."LastPlaybackCheckInPositionTicks",
               "LastPausedAtMs" = excluded."LastPausedAtMs",
               "HeartbeatAtMs" = excluded."HeartbeatAtMs",
               "ExpiresAtMs" = excluded."ExpiresAtMs",
               "RowVersion" = "FerrofinSessions"."RowVersion" + 1
           RETURNING *"#
    );
    sql::query_as::<SessionRecord>(SQL)
        .bind(record.id.as_str())
        .bind(record.session_key.as_str())
        .bind(record.user_id.as_deref())
        .bind(record.user_name.as_deref())
        .bind(record.client.as_deref())
        .bind(record.device_id.as_str())
        .bind(record.device_name.as_deref())
        .bind(record.application_version.as_deref())
        .bind(record.remote_end_point.as_deref())
        .bind(record.server_id.as_deref())
        .bind(record.owner_instance_id.as_deref())
        .bind(record.owner_expires_at_ms)
        .bind(record.socket_count)
        .bind(record.capabilities.as_str())
        .bind(record.play_state.as_str())
        .bind(record.now_playing_item_id.as_deref())
        .bind(record.now_playing_item.as_deref())
        .bind(record.now_viewing_item.as_deref())
        .bind(record.playlist_item_id.as_deref())
        .bind(record.now_playing_queue.as_str())
        .bind(record.transcoding_info.as_deref())
        .bind(record.additional_users.as_str())
        .bind(record.user_primary_image_tag.as_deref())
        .bind(record.has_custom_device_name)
        .bind(record.is_playing)
        .bind(record.last_activity_at_ms)
        .bind(record.last_playback_check_in_at_ms)
        .bind(record.last_playback_check_in_position_ticks)
        .bind(record.last_paused_at_ms)
        .bind(record.heartbeat_at_ms)
        .bind(record.expires_at_ms)
        .bind(record.row_version)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// The live session with `session_key`, if any.
///
/// A row past its idle window is invisible at once, even before the sweep
/// deletes it.
///
/// # Errors
/// A database error.
pub async fn by_key(conn: &mut Conn<'_>, session_key: &str) -> Result<Option<SessionRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        session_columns!(),
        r#" FROM "FerrofinSessions"
           WHERE "SessionKey" = ?1 AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    sql::query_as::<SessionRecord>(SQL)
        .bind(session_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// The live session with `id`, if any.
///
/// # Errors
/// A database error.
pub async fn by_id(conn: &mut Conn<'_>, id: &str) -> Result<Option<SessionRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        session_columns!(),
        r#" FROM "FerrofinSessions"
           WHERE "Id" = ?1 AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    sql::query_as::<SessionRecord>(SQL)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// The session with `id` whatever its expiry, for conflict re-reads.
///
/// # Errors
/// A database error.
pub async fn by_id_any(conn: &mut Conn<'_>, id: &str) -> Result<Option<SessionRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        session_columns!(),
        r#" FROM "FerrofinSessions" WHERE "Id" = ?1"#
    );
    sql::query_as::<SessionRecord>(SQL)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Applies the fields `desired` changed relative to `base` onto `current`, the
/// row another writer committed: fields this operation did not touch keep the
/// concurrent writer's values. The primary key and row version come from
/// `current`.
#[must_use]
pub fn merge_change(
    base: &SessionRecord,
    desired: &SessionRecord,
    current: &SessionRecord,
) -> SessionRecord {
    macro_rules! keep {
        ($field:ident) => {
            if desired.$field != base.$field {
                desired.$field.clone()
            } else {
                current.$field.clone()
            }
        };
    }
    SessionRecord {
        id: current.id.clone(),
        session_key: current.session_key.clone(),
        user_id: keep!(user_id),
        user_name: keep!(user_name),
        client: keep!(client),
        device_id: keep!(device_id),
        device_name: keep!(device_name),
        application_version: keep!(application_version),
        remote_end_point: keep!(remote_end_point),
        server_id: keep!(server_id),
        owner_instance_id: keep!(owner_instance_id),
        owner_expires_at_ms: keep!(owner_expires_at_ms),
        socket_count: keep!(socket_count),
        capabilities: keep!(capabilities),
        play_state: keep!(play_state),
        now_playing_item_id: keep!(now_playing_item_id),
        now_playing_item: keep!(now_playing_item),
        now_viewing_item: keep!(now_viewing_item),
        playlist_item_id: keep!(playlist_item_id),
        now_playing_queue: keep!(now_playing_queue),
        transcoding_info: keep!(transcoding_info),
        additional_users: keep!(additional_users),
        user_primary_image_tag: keep!(user_primary_image_tag),
        has_custom_device_name: keep!(has_custom_device_name),
        is_playing: keep!(is_playing),
        last_activity_at_ms: keep!(last_activity_at_ms),
        last_playback_check_in_at_ms: keep!(last_playback_check_in_at_ms),
        last_playback_check_in_position_ticks: keep!(last_playback_check_in_position_ticks),
        last_paused_at_ms: keep!(last_paused_at_ms),
        heartbeat_at_ms: keep!(heartbeat_at_ms),
        expires_at_ms: keep!(expires_at_ms),
        row_version: current.row_version,
    }
}

/// Every live session, in id order.
///
/// # Errors
/// A database error.
pub async fn live(conn: &mut Conn<'_>) -> Result<Vec<SessionRecord>> {
    const SQL: &str = concat!(
        r#"SELECT "#,
        session_columns!(),
        r#" FROM "FerrofinSessions"
           WHERE "ExpiresAtMs" > "#,
        now_ms_sql!(),
        r#" ORDER BY "Id""#
    );
    sql::query_as::<SessionRecord>(SQL)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Updates one session if it is still at `expected_version`, and returns the
/// new row. `None` means another writer won: re-read and retry.
///
/// # Errors
/// A database error.
pub async fn update(
    conn: &mut Conn<'_>,
    record: &SessionRecord,
    expected_version: i64,
) -> Result<Option<SessionRecord>> {
    const SQL: &str = r#"UPDATE "FerrofinSessions" SET
               "UserId" = ?1, "UserName" = ?2, "Client" = ?3, "DeviceId" = ?4, "DeviceName" = ?5,
               "ApplicationVersion" = ?6, "RemoteEndPoint" = ?7, "ServerId" = ?8,
               "OwnerInstanceId" = ?9, "OwnerExpiresAtMs" = ?10, "SocketCount" = ?11,
               "Capabilities" = ?12, "PlayState" = ?13, "NowPlayingItemId" = ?14,
               "NowPlayingItem" = ?15, "NowViewingItem" = ?16, "PlaylistItemId" = ?17,
               "NowPlayingQueue" = ?18, "TranscodingInfo" = ?19, "AdditionalUsers" = ?20,
               "UserPrimaryImageTag" = ?21, "HasCustomDeviceName" = ?22, "IsPlaying" = ?23,
               "LastActivityAtMs" = ?24, "LastPlaybackCheckInAtMs" = ?25,
               "LastPlaybackCheckInPositionTicks" = ?26, "LastPausedAtMs" = ?27,
               "HeartbeatAtMs" = ?28, "ExpiresAtMs" = ?29, "RowVersion" = "RowVersion" + 1
           WHERE "Id" = ?30 AND "RowVersion" = ?31
           RETURNING *"#;
    sql::query_as::<SessionRecord>(SQL)
        .bind(record.user_id.as_deref())
        .bind(record.user_name.as_deref())
        .bind(record.client.as_deref())
        .bind(record.device_id.as_str())
        .bind(record.device_name.as_deref())
        .bind(record.application_version.as_deref())
        .bind(record.remote_end_point.as_deref())
        .bind(record.server_id.as_deref())
        .bind(record.owner_instance_id.as_deref())
        .bind(record.owner_expires_at_ms)
        .bind(record.socket_count)
        .bind(record.capabilities.as_str())
        .bind(record.play_state.as_str())
        .bind(record.now_playing_item_id.as_deref())
        .bind(record.now_playing_item.as_deref())
        .bind(record.now_viewing_item.as_deref())
        .bind(record.playlist_item_id.as_deref())
        .bind(record.now_playing_queue.as_str())
        .bind(record.transcoding_info.as_deref())
        .bind(record.additional_users.as_str())
        .bind(record.user_primary_image_tag.as_deref())
        .bind(record.has_custom_device_name)
        .bind(record.is_playing)
        .bind(record.last_activity_at_ms)
        .bind(record.last_playback_check_in_at_ms)
        .bind(record.last_playback_check_in_position_ticks)
        .bind(record.last_paused_at_ms)
        .bind(record.heartbeat_at_ms)
        .bind(record.expires_at_ms)
        .bind(record.id.as_str())
        .bind(expected_version)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Refreshes one session's activity and idle deadline from the database clock.
///
/// # Errors
/// A database error.
pub async fn touch(conn: &mut Conn<'_>, id: &str, idle_ms: i64) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "LastActivityAtMs" = "#,
        now_ms_sql!(),
        r#", "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "ExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "RowVersion" = "RowVersion" + 1
            WHERE "Id" = ?2"#
    );
    Ok(sql::query(SQL)
        .bind(idle_ms)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Makes `instance_id` the session's owner until `owner_ttl_ms` from now, and
/// counts one socket.
///
/// # Errors
/// A database error.
pub async fn claim_owner(
    conn: &mut Conn<'_>,
    id: &str,
    instance_id: &str,
    owner_ttl_ms: i64,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "OwnerInstanceId" = ?1, "OwnerExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2,
                  "SocketCount" = "SocketCount" + 1, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "RowVersion" = "RowVersion" + 1
            WHERE "Id" = ?3"#
    );
    Ok(sql::query(SQL)
        .bind(instance_id)
        .bind(owner_ttl_ms)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Refreshes an owner's heartbeat without changing the socket count.
///
/// # Errors
/// A database error.
pub async fn heartbeat_owner(
    conn: &mut Conn<'_>,
    id: &str,
    instance_id: &str,
    owner_ttl_ms: i64,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "OwnerExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "RowVersion" = "RowVersion" + 1
            WHERE "Id" = ?2 AND "OwnerInstanceId" = ?3"#
    );
    Ok(sql::query(SQL)
        .bind(owner_ttl_ms)
        .bind(id)
        .bind(instance_id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Registers one live socket on the session for `instance_id`: claims ownership
/// when the row is unowned or its owner has lapsed, and counts the socket.
///
/// # Errors
/// A database error.
pub async fn add_socket(
    conn: &mut Conn<'_>,
    id: &str,
    instance_id: &str,
    owner_ttl_ms: i64,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "OwnerInstanceId" = CASE
                      WHEN "OwnerInstanceId" IS NULL OR "OwnerInstanceId" = ?1
                           OR "OwnerExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#" THEN ?1 ELSE "OwnerInstanceId" END,
                  "OwnerExpiresAtMs" = CASE
                      WHEN "OwnerInstanceId" IS NULL OR "OwnerInstanceId" = ?1
                           OR "OwnerExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#" THEN "#,
        now_ms_sql!(),
        r#" + ?2 ELSE "OwnerExpiresAtMs" END,
                  "SocketCount" = "SocketCount" + 1,
                  "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "RowVersion" = "RowVersion" + 1
            WHERE "Id" = ?3"#
    );
    Ok(sql::query(SQL)
        .bind(instance_id)
        .bind(owner_ttl_ms)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Refreshes ownership of every unexpired session this instance owns.
///
/// # Errors
/// A database error.
pub async fn heartbeat_owned(
    conn: &mut Conn<'_>,
    instance_id: &str,
    owner_ttl_ms: i64,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "OwnerExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?1, "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "RowVersion" = "RowVersion" + 1
            WHERE "OwnerInstanceId" = ?2 AND "OwnerExpiresAtMs" > "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .bind(owner_ttl_ms)
        .bind(instance_id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Claims a session whose owner is absent or lapsed for `instance_id` without
/// changing its socket count (a live socket already counted by `add_socket`).
///
/// # Errors
/// A database error.
pub async fn take_over_owner(
    conn: &mut Conn<'_>,
    id: &str,
    instance_id: &str,
    owner_ttl_ms: i64,
) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "OwnerInstanceId" = ?1, "OwnerExpiresAtMs" = "#,
        now_ms_sql!(),
        r#" + ?2,
                  "SocketCount" = CASE WHEN "SocketCount" > 0 THEN "SocketCount" ELSE 1 END,
                  "HeartbeatAtMs" = "#,
        now_ms_sql!(),
        r#",
                  "RowVersion" = "RowVersion" + 1
            WHERE "Id" = ?3
              AND ("OwnerInstanceId" IS NULL OR "OwnerInstanceId" = ?1 OR "OwnerExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#")"#
    );
    Ok(sql::query(SQL)
        .bind(instance_id)
        .bind(owner_ttl_ms)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Drops one socket from the session's owner; the last one clears ownership.
///
/// # Errors
/// A database error.
pub async fn release_socket(conn: &mut Conn<'_>, id: &str) -> Result<u64> {
    const SQL: &str = r#"UPDATE "FerrofinSessions"
              SET "SocketCount" = CASE WHEN "SocketCount" > 0 THEN "SocketCount" - 1 ELSE 0 END,
                  "OwnerInstanceId" = CASE WHEN "SocketCount" <= 1 THEN NULL ELSE "OwnerInstanceId" END,
                  "OwnerExpiresAtMs" = CASE WHEN "SocketCount" <= 1 THEN 0 ELSE "OwnerExpiresAtMs" END,
                  "RowVersion" = "RowVersion" + 1
            WHERE "Id" = ?1"#;
    Ok(sql::query(SQL)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Clears every owner whose heartbeat lapsed and returns how many it cleared.
///
/// The row itself stays: the session lives until its idle window, so a
/// restarting client reconnects to the same id.
///
/// # Errors
/// A database error.
pub async fn expire_owners(conn: &mut Conn<'_>) -> Result<u64> {
    const SQL: &str = concat!(
        r#"UPDATE "FerrofinSessions"
              SET "OwnerInstanceId" = NULL, "OwnerExpiresAtMs" = 0, "SocketCount" = 0,
                  "RowVersion" = "RowVersion" + 1
            WHERE "OwnerInstanceId" IS NOT NULL AND "OwnerExpiresAtMs" <= "#,
        now_ms_sql!()
    );
    Ok(sql::query(SQL)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// How many live sessions `user_id` holds, for the admission limit.
///
/// # Errors
/// A database error.
pub async fn count_for_user(conn: &mut Conn<'_>, user_id: &str) -> Result<i64> {
    const SQL: &str = concat!(
        r#"SELECT COUNT(*) AS "Total" FROM "FerrofinSessions"
           WHERE "UserId" = ?1 AND "ExpiresAtMs" > "#,
        now_ms_sql!()
    );
    sql::query_scalar::<i64>(SQL)
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Serialises an admission decision across pods for one user.
///
/// PostgreSQL takes the transaction-scoped advisory lock; SQLite already has
/// one writer connection, so it needs nothing. The caller counts and inserts
/// inside the same transaction.
///
/// # Errors
/// A database error.
pub async fn lock_admission(conn: &mut Conn<'_>, user_id: &str) -> Result<()> {
    if conn.backend() != Backend::Postgres {
        return Ok(());
    }
    let key = admission_key(user_id);
    sql::query("SELECT pg_advisory_xact_lock(?1)")
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The advisory-lock key of one user: a 63-bit FNV-1a of the stored GUID text
/// so every pod computes the same number.
fn admission_key(user_id: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in user_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    i64::try_from(hash & 0x7fff_ffff_ffff_ffff).unwrap_or(i64::MAX)
}

/// How many session rows there are, expired ones included.
///
/// # Errors
/// A database error.
pub async fn count_all(conn: &mut Conn<'_>) -> Result<i64> {
    sql::query_scalar::<i64>(r#"SELECT COUNT(*) FROM "FerrofinSessions""#)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Deletes up to 100 sessions whose idle window passed, and returns the rows
/// in deletion order so the caller can run the end-of-session cleanup even for
/// sessions this pod never had in its memory.
///
/// # Errors
/// A database error.
pub async fn expire_sessions(conn: &mut Conn<'_>) -> Result<Vec<SessionRecord>> {
    const SQL: &str = concat!(
        r#"DELETE FROM "FerrofinSessions"
            WHERE "Id" IN (
                SELECT "Id" FROM "FerrofinSessions"
                 WHERE "ExpiresAtMs" <= "#,
        now_ms_sql!(),
        r#" ORDER BY "ExpiresAtMs" LIMIT 100
            )
        RETURNING "#,
        session_columns!()
    );
    sql::query_as::<SessionRecord>(SQL)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Deletes one session by id and returns it, for a logout or a closed socket.
///
/// # Errors
/// A database error.
pub async fn delete(conn: &mut Conn<'_>, id: &str) -> Result<Option<SessionRecord>> {
    const SQL: &str = concat!(
        r#"DELETE FROM "FerrofinSessions" WHERE "Id" = ?1 RETURNING "#,
        session_columns!()
    );
    sql::query_as::<SessionRecord>(SQL)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Pairs a viewer with an open live stream.
///
/// A re-report with a new play-session id replaces the old pairing.
///
/// # Errors
/// A database error.
pub async fn add_live_stream_session(
    conn: &mut Conn<'_>,
    live_stream_id: &str,
    session_id: &str,
    play_session_id: &str,
) -> Result<()> {
    sql::query(
        r#"INSERT INTO "FerrofinLiveStreamSessions" ("LiveStreamId", "SessionId", "PlaySessionId")
           VALUES (?1, ?2, ?3)
           ON CONFLICT ("LiveStreamId", "SessionId") DO UPDATE SET
               "PlaySessionId" = excluded."PlaySessionId""#,
    )
    .bind(live_stream_id)
    .bind(session_id)
    .bind(play_session_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Releases a viewer from a live stream under either of its ids.
///
/// The pairing is load-bearing: a viewer is known by both its session id and
/// its play-session id, and one release drops the pairing that names either,
/// so a duplicate `PlaybackStopped` cannot tear down a tuner another viewer
/// still holds. `remaining` is what the caller checks before closing.
///
/// # Errors
/// A database error.
pub async fn release_live_stream_session(
    conn: &mut Conn<'_>,
    live_stream_id: &str,
    first_id: &str,
    second_id: &str,
) -> Result<ReleasedViewers> {
    let removed: Vec<(String, String)> = sql::query_as(
        r#"DELETE FROM "FerrofinLiveStreamSessions"
            WHERE "LiveStreamId" = ?1 AND ("SessionId" = ?2 OR "PlaySessionId" = ?3)
        RETURNING "SessionId", "PlaySessionId""#,
    )
    .bind(live_stream_id)
    .bind(first_id)
    .bind(second_id)
    .fetch_all(&mut *conn)
    .await?;
    let remaining = sql::query_scalar::<i64>(
        r#"SELECT COUNT(*) FROM "FerrofinLiveStreamSessions" WHERE "LiveStreamId" = ?1"#,
    )
    .bind(live_stream_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(ReleasedViewers { removed, remaining })
}

/// Every viewer of `live_stream_id`.
///
/// # Errors
/// A database error.
pub async fn live_stream_sessions(
    conn: &mut Conn<'_>,
    live_stream_id: &str,
) -> Result<Vec<LiveStreamSessionRecord>> {
    sql::query_as::<LiveStreamSessionRecord>(
        r#"SELECT "LiveStreamId", "SessionId", "PlaySessionId" FROM "FerrofinLiveStreamSessions"
            WHERE "LiveStreamId" = ?1 ORDER BY "SessionId""#,
    )
    .bind(live_stream_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// Every live stream `session_id` consumes.
///
/// # Errors
/// A database error.
pub async fn live_streams_for_session(
    conn: &mut Conn<'_>,
    session_id: &str,
) -> Result<Vec<LiveStreamSessionRecord>> {
    sql::query_as::<LiveStreamSessionRecord>(
        r#"SELECT "LiveStreamId", "SessionId", "PlaySessionId" FROM "FerrofinLiveStreamSessions"
            WHERE "SessionId" = ?1 ORDER BY "LiveStreamId""#,
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// Drops every live-stream pairing of a session that ended, and returns the
/// stream ids it leaves with no viewer.
///
/// # Errors
/// A database error.
pub async fn release_session_from_live_streams(
    conn: &mut Conn<'_>,
    session_id: &str,
) -> Result<Vec<String>> {
    let removed: Vec<String> = sql::query_scalar(
        r#"DELETE FROM "FerrofinLiveStreamSessions" WHERE "SessionId" = ?1 RETURNING "LiveStreamId""#,
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut emptied = Vec::new();
    let mut streams = removed;
    streams.sort();
    streams.dedup();
    for stream_id in streams {
        let remaining = sql::query_scalar::<i64>(
            r#"SELECT COUNT(*) FROM "FerrofinLiveStreamSessions" WHERE "LiveStreamId" = ?1"#,
        )
        .bind(&stream_id)
        .fetch_one(&mut *conn)
        .await?;
        if remaining == 0 {
            emptied.push(stream_id);
        }
    }
    Ok(emptied)
}

/// Whether `db` is the backend whose sessions live in `FerrofinSessions`.
#[must_use]
pub fn durable_sessions(db: &Database) -> bool {
    db.backend() == Backend::Postgres
}

#[cfg(test)]
mod tests {
    use super::admission_key;

    #[test]
    fn admission_key_is_stable_and_fits_a_postgres_bigint() {
        let key = admission_key("0123456789abcdef0123456789abcdef");
        assert_eq!(key, admission_key("0123456789abcdef0123456789abcdef"));
        assert!(key >= 0, "the key must be a non-negative bigint");
        assert_ne!(key, admission_key("another-user"));
    }
}
