//! Row reads and writes for the DVR — timers and recordings.
//!
//! The SQL boundary keeps raw queries in repository modules; the scheduler and
//! the recorder in [`crate::dvr`] and [`crate::manager`] compose these with the
//! capture logic and the DTO-service projection.

use chrono::{DateTime, Utc};
use ferrofin_db::Database;
use ferrofin_db::sql::{self, Conn, QueryBuilder};
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_model::live_tv::{RecordingQuery, RecordingStatus, SeriesTimerInfoDto, TimerInfoDto};
use uuid::Uuid;

use ferrofin_traits::error::{ServiceError, db_err};

use crate::projection::RecordingRow;

/// The columns a recording read returns, joined to its channel for the
/// `ChannelName` `AddInfoToRecordingDto` sets from the channel item.
const RECORDING_SELECT: &str = r#"SELECT r."Id",r."ChannelId",r."TimerId",r."SeriesTimerId",
              r."Name",r."Overview",r."StartDate",r."EndDate",r."Status",r."Path",
              r."DateCreated",r."EpisodeTitle",r."ProductionYear",r."SeasonNumber",
              r."EpisodeNumber",r."ProgramId",r."ExternalProgramId",
              r."PrePaddingSeconds",r."PostPaddingSeconds",
              r."IsMovie",r."IsSeries",r."IsNews",r."IsKids",r."IsSports",
              r."IsLive",r."IsRepeat",r."IsPremiere",
              c."Name" AS "ChannelName"
       FROM "FerrofinLiveTvRecordings" r
       LEFT JOIN "FerrofinLiveTvChannels" c ON c."Id" = r."ChannelId""#;

/// Inserts or replaces one timer, storing the whole DTO as JSON so a `GET`
/// round-trips exactly what was posted.
///
/// `is_manual` is `TimerInfo.IsManual` — whether a person asked for this exact
/// recording rather than a series timer scheduling it. It is STICKY-TRUE: an
/// update raises the stored flag but never clears it (`MAX` in the `ON CONFLICT`
/// clause below). That is exactly what upstream does with the field, because
/// every assignment in `DefaultLiveTvService` writes `true` and none writes
/// `false` — `:178` on a manual cancel, `:227` on reviving a cancelled timer by
/// hand, `:255` on a manual create, `:302` when a series timer adopts an
/// existing timer — and the one read-back (`:745`,
/// `timer.IsManual = existingTimer.IsManual`) copies the stored value forward
/// rather than resetting it. Writing it on INSERT only would silently drop
/// every one of those four, which is what `persist_manual_timer` on an
/// already-stored row means.
///
/// # Errors
///
/// Fails when the write fails, or when the DTO cannot be serialized.
pub async fn upsert_timer(
    db: &Database,
    timer: &TimerInfoDto,
    is_manual: bool,
) -> Result<String, ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    upsert_timer_on(&mut conn, timer, is_manual).await
}

/// [`upsert_timer`] inside an existing connection/transaction.
///
/// # Errors
/// As [`upsert_timer`].
pub async fn upsert_timer_on(
    conn: &mut Conn<'_>,
    timer: &TimerInfoDto,
    is_manual: bool,
) -> Result<String, ServiceError> {
    let id = timer.base.id.clone().unwrap_or_default();
    let data = serde_json::to_string(timer).map_err(|e| {
        ServiceError::from(crate::error::LiveTvError::serialize("serialize timer", e))
    })?;
    sql::query(
        r#"INSERT INTO "FerrofinLiveTvTimers"
           ("Id","ChannelId","ProgramId","SeriesTimerId","Name","StartDate","EndDate","Status",
            "PrePaddingSeconds","PostPaddingSeconds","Data","IsManual")
           VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
           ON CONFLICT("Id") DO UPDATE SET
             "ChannelId"=excluded."ChannelId","ProgramId"=excluded."ProgramId",
             "SeriesTimerId"=excluded."SeriesTimerId","Name"=excluded."Name",
             "StartDate"=excluded."StartDate","EndDate"=excluded."EndDate",
             "Status"=excluded."Status","Data"=excluded."Data",
             "IsManual"=MAX("FerrofinLiveTvTimers"."IsManual",excluded."IsManual")"#,
    )
    .bind(&id)
    .bind(guid_to_db(timer.base.channel_id))
    .bind(&timer.base.program_id)
    .bind(&timer.series_timer_id)
    .bind(timer.base.name.clone().unwrap_or_default())
    .bind(datetime_to_db(timer.base.start_date))
    .bind(datetime_to_db(timer.base.end_date))
    .bind(status_name(timer.status))
    .bind(timer.base.pre_padding_seconds)
    .bind(timer.base.post_padding_seconds)
    .bind(&data)
    .bind(i32::from(is_manual))
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(id)
}

/// Writes `timer` over its stored row unless that row is gone or `Cancelled`,
/// and says whether it did. `IsManual` stays as it is.
///
/// A capture's writes go through this: a cancel that lands while the capture
/// starts or settles deletes the row or marks it `Cancelled`, and
/// [`upsert_timer`] would bring the timer back.
///
/// # Errors
///
/// Fails when the write fails, or when the DTO cannot be serialized.
pub async fn update_uncancelled_timer(
    db: &Database,
    timer: &TimerInfoDto,
) -> Result<bool, ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    update_uncancelled_timer_on(&mut conn, timer).await
}

/// [`update_uncancelled_timer`] inside an existing connection/transaction.
///
/// # Errors
/// As [`update_uncancelled_timer`].
pub async fn update_uncancelled_timer_on(
    conn: &mut Conn<'_>,
    timer: &TimerInfoDto,
) -> Result<bool, ServiceError> {
    let data = serde_json::to_string(timer).map_err(|e| {
        ServiceError::from(crate::error::LiveTvError::serialize("serialize timer", e))
    })?;
    let updated = sql::query(
        r#"UPDATE "FerrofinLiveTvTimers" SET
             "ChannelId"=?2,"ProgramId"=?3,"SeriesTimerId"=?4,"Name"=?5,
             "StartDate"=?6,"EndDate"=?7,"Status"=?8,"Data"=?9
           WHERE "Id"=?1 AND "Status" <> 'Cancelled'"#,
    )
    .bind(timer.base.id.clone().unwrap_or_default())
    .bind(guid_to_db(timer.base.channel_id))
    .bind(&timer.base.program_id)
    .bind(&timer.series_timer_id)
    .bind(timer.base.name.clone().unwrap_or_default())
    .bind(datetime_to_db(timer.base.start_date))
    .bind(datetime_to_db(timer.base.end_date))
    .bind(status_name(timer.status))
    .bind(&data)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(updated.rows_affected() > 0)
}

/// Whether the timer with this id was created by hand (`TimerInfo.IsManual`).
///
/// A timer that is not there is not manual — upstream reads the flag off a
/// `TimerInfo` it already holds, so the question only arises for a row that
/// exists.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn timer_is_manual(db: &Database, id: &str) -> Result<bool, ServiceError> {
    let flag: Option<i64> =
        sql::query_scalar(r#"SELECT "IsManual" FROM "FerrofinLiveTvTimers" WHERE "Id" = ?1"#)
            .bind(id)
            .fetch_optional(db.pool())
            .await
            .map_err(db_err)?;
    Ok(flag.is_some_and(|f| f != 0))
}

/// One stored series timer's row: the published DTO JSON, unparsed, the
/// external id it was derived from, and the listings series id the fan-out
/// queries with. The caller parses the JSON, so a row that does not parse is
/// reported where the manager keeps its record of them.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn series_timer_row(
    db: &Database,
    id: &str,
) -> Result<Option<(String, String, Option<String>)>, ServiceError> {
    sql::query_as(
        r#"SELECT "Data","ExternalId","SeriesId" FROM "FerrofinLiveTvSeriesTimers"
           WHERE "Id" = ?1"#,
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await
    .map_err(db_err)
}

/// Every stored series timer as `(Id, Data, SeriesId)`: its id, the published
/// DTO JSON, unparsed (as [`series_timer_row`] leaves it), and the listings
/// series id its artwork is found by. In stored order.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn series_timer_rows(
    db: &Database,
) -> Result<Vec<(String, String, Option<String>)>, ServiceError> {
    sql::query_as(
        r#"SELECT "Id","Data","SeriesId" FROM "FerrofinLiveTvSeriesTimers" ORDER BY rowid"#,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// Every stored series timer with a listings series id, as `(Id, Name,
/// SeriesId)` from the promoted columns, in stored order: all that a guide
/// page's series-timer link needs, with no DTO JSON parsed.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn series_timer_series_ids(
    db: &Database,
) -> Result<Vec<(String, String, String)>, ServiceError> {
    sql::query_as(
        r#"SELECT "Id","Name","SeriesId" FROM "FerrofinLiveTvSeriesTimers"
           WHERE "SeriesId" IS NOT NULL ORDER BY rowid"#,
    )
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// Inserts or replaces one series timer, DTO and identity columns together.
///
/// # Errors
///
/// Fails when the write fails, or when the DTO cannot be serialized.
pub async fn upsert_series_timer(
    db: &Database,
    timer: &SeriesTimerInfoDto,
    external_id: &str,
    series_id: Option<&str>,
) -> Result<(), ServiceError> {
    let data = serde_json::to_string(timer).map_err(|e| {
        ServiceError::from(crate::error::LiveTvError::serialize("serialize timer", e))
    })?;
    sql::query(
        r#"INSERT INTO "FerrofinLiveTvSeriesTimers"
           ("Id","ChannelId","ProgramId","Name","Data","ExternalId","SeriesId")
           VALUES (?1,?2,?3,?4,?5,?6,?7)
           ON CONFLICT("Id") DO UPDATE SET
             "ChannelId"=excluded."ChannelId","ProgramId"=excluded."ProgramId",
             "Name"=excluded."Name","Data"=excluded."Data",
             "ExternalId"=excluded."ExternalId","SeriesId"=excluded."SeriesId""#,
    )
    .bind(timer.base.id.clone().unwrap_or_default())
    .bind(guid_to_db(timer.base.channel_id))
    .bind(&timer.base.program_id)
    .bind(timer.base.name.clone().unwrap_or_default())
    .bind(&data)
    .bind(external_id)
    .bind(series_id)
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    Ok(())
}

/// The ids of every timer a series timer scheduled.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn timer_ids_for_series(
    db: &Database,
    series_timer_id: &str,
) -> Result<Vec<String>, ServiceError> {
    sql::query_scalar(r#"SELECT "Id" FROM "FerrofinLiveTvTimers" WHERE "SeriesTimerId" = ?1"#)
        .bind(series_timer_id)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// The `(Id, Data)` rows of the timers a series timer scheduled on this
/// channel at this start that have not `Completed`, unparsed, in stored
/// order.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn series_timers_at(
    db: &Database,
    series_timer_id: &str,
    channel_id: Uuid,
    start: DateTime<Utc>,
) -> Result<Vec<(String, String)>, ServiceError> {
    sql::query_as(
        r#"SELECT "Id","Data" FROM "FerrofinLiveTvTimers"
           WHERE "SeriesTimerId" = ?1 AND "ChannelId" = ?2 AND "StartDate" = ?3
             AND "Status" <> 'Completed'
           ORDER BY rowid"#,
    )
    .bind(series_timer_id)
    .bind(guid_to_db(channel_id))
    .bind(datetime_to_db(start))
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// Moves the stored timer `old_id` to `timer`'s id, with `timer` as its DTO.
/// Its other columns, `IsManual` among them, stay as they are.
///
/// # Errors
///
/// Fails when the write fails (a row already holding the new id, say), or
/// when the DTO cannot be serialized.
pub async fn rekey_timer(
    db: &Database,
    old_id: &str,
    timer: &TimerInfoDto,
) -> Result<(), ServiceError> {
    let data = serde_json::to_string(timer).map_err(|e| {
        ServiceError::from(crate::error::LiveTvError::serialize("serialize timer", e))
    })?;
    sql::query(r#"UPDATE "FerrofinLiveTvTimers" SET "Id" = ?1, "Data" = ?2 WHERE "Id" = ?3"#)
        .bind(timer.base.id.clone().unwrap_or_default())
        .bind(&data)
        .bind(old_id)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    Ok(())
}

/// The `(Id, Data)` rows of the stored timers whose `ProgramId` or
/// `ExternalProgramId` names this programme, unparsed, in stored order.
///
/// Port of `TimerManager.GetTimerByProgramId` (the first match), widened to
/// accept either spelling of the programme id, because the two travel together
/// on the DTO. Every match is returned so the caller can skip, and report, a
/// row that does not parse and take the next, as upstream's list never holds
/// one.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn timers_for_program(
    db: &Database,
    program_id: &str,
    external_program_id: Option<&str>,
) -> Result<Vec<(String, String)>, ServiceError> {
    sql::query_as(
        r#"SELECT "Id","Data" FROM "FerrofinLiveTvTimers"
           WHERE "ProgramId" IS NOT NULL
             AND ("ProgramId" = ?1 COLLATE NOCASE OR "ProgramId" = ?2 COLLATE NOCASE)
           ORDER BY rowid"#,
    )
    .bind(program_id)
    .bind(external_program_id.unwrap_or(program_id))
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// The `(Id, Data)` rows of the timers that are not `Completed` and whose
/// `ProgramId` is one of `program_ids` (ignoring ASCII case), unparsed, in
/// `StartDate` order (ties in insertion order, as upstream's stable `OrderBy`
/// over `timers.json`).
///
/// The slice of `GetTimersAsync` a programme page's `AddRecordingInfo` can
/// match, read with the promoted columns so the rest of the table (every
/// completed recording's timer, every other programme's) is never parsed.
///
/// # Errors
///
/// Fails when the read fails, or when the ids cannot be serialized.
pub async fn scheduled_timers_for_programs(
    db: &Database,
    program_ids: &[String],
) -> Result<Vec<(String, String)>, ServiceError> {
    let ids = serde_json::to_string(program_ids).map_err(|e| {
        ServiceError::from(crate::error::LiveTvError::serialize(
            "serialize program ids",
            e,
        ))
    })?;
    // One JSON-array bind, not one per id: a guide page has no row limit.
    sql::query_as(
        r#"SELECT "Id","Data" FROM "FerrofinLiveTvTimers"
           WHERE "Status" <> 'Completed'
             AND "ProgramId" COLLATE NOCASE IN (SELECT value FROM json_each(?1))
           ORDER BY "StartDate", rowid"#,
    )
    .bind(ids)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// Inserts the row a capture is about to fill.
///
/// # Errors
///
/// Fails when the write fails.
#[allow(clippy::too_many_arguments)] // one argument per stored recording column
pub async fn insert_recording(
    db: &Database,
    recording_id: Uuid,
    timer: &crate::dvr::TimerRecordingInfo,
    path: &std::path::Path,
    created: DateTime<Utc>,
) -> Result<(), ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    insert_recording_on(&mut conn, recording_id, timer, path, created).await
}

/// [`insert_recording`] inside an existing connection/transaction.
///
/// # Errors
/// As [`insert_recording`].
#[allow(clippy::too_many_arguments)]
pub async fn insert_recording_on(
    conn: &mut Conn<'_>,
    recording_id: Uuid,
    timer: &crate::dvr::TimerRecordingInfo,
    path: &std::path::Path,
    created: DateTime<Utc>,
) -> Result<(), ServiceError> {
    sql::query(
        r#"INSERT INTO "FerrofinLiveTvRecordings"
           ("Id","ChannelId","TimerId","SeriesTimerId","Name","Overview","StartDate","EndDate",
            "Status","Path","DateCreated","EpisodeTitle","ProductionYear","SeasonNumber",
            "EpisodeNumber","ProgramId","ExternalProgramId","PrePaddingSeconds",
            "PostPaddingSeconds","IsMovie","IsSeries","IsNews","IsKids","IsSports","IsLive",
            "IsRepeat","IsPremiere")
           VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,
                   ?22,?23,?24,?25,?26,?27)"#,
    )
    .bind(guid_to_db(recording_id))
    .bind(guid_to_db(timer.channel_id))
    .bind(&timer.id)
    .bind(&timer.series_timer_id)
    .bind(&timer.name)
    .bind(&timer.overview)
    .bind(datetime_to_db(timer.start_date))
    .bind(datetime_to_db(timer.end_date))
    .bind(status_name(RecordingStatus::InProgress))
    .bind(path.display().to_string())
    .bind(datetime_to_db(created))
    .bind(&timer.episode_title)
    .bind(timer.production_year)
    .bind(timer.season_number)
    .bind(timer.episode_number)
    .bind(&timer.program_id)
    .bind(&timer.external_program_id)
    .bind(timer.pre_padding_seconds)
    .bind(timer.post_padding_seconds)
    .bind(timer.is_movie)
    .bind(timer.is_program_series)
    .bind(timer.is_news)
    .bind(timer.is_kids)
    .bind(timer.is_sports)
    .bind(timer.is_live)
    .bind(timer.is_repeat)
    .bind(timer.is_premiere)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Moves a recording to its final status, recording where the file ended up.
///
/// # Errors
///
/// Fails when the write fails.
pub async fn finish_recording(
    db: &Database,
    recording_id: Uuid,
    status: RecordingStatus,
    path: Option<&str>,
) -> Result<(), ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    finish_recording_on(&mut conn, recording_id, status, path).await
}

/// [`finish_recording`] inside an existing connection/transaction.
///
/// # Errors
/// As [`finish_recording`].
pub async fn finish_recording_on(
    conn: &mut Conn<'_>,
    recording_id: Uuid,
    status: RecordingStatus,
    path: Option<&str>,
) -> Result<(), ServiceError> {
    sql::query(
        r#"UPDATE "FerrofinLiveTvRecordings" SET "Status" = ?2, "Path" = ?3 WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(recording_id))
    .bind(status_name(status))
    .bind(path)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Deletes one recording row.
///
/// # Errors
///
/// Fails when the write fails.
pub async fn delete_recording(db: &Database, recording_id: Uuid) -> Result<(), ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    delete_recording_on(&mut conn, recording_id).await
}

/// [`delete_recording`] inside an existing connection/transaction.
///
/// # Errors
/// As [`delete_recording`].
pub async fn delete_recording_on(
    conn: &mut Conn<'_>,
    recording_id: Uuid,
) -> Result<(), ServiceError> {
    sql::query(r#"DELETE FROM "FerrofinLiveTvRecordings" WHERE "Id" = ?1"#)
        .bind(guid_to_db(recording_id))
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// The in-progress recording row of `timer_id`, if any: `(Id, Path)`. Used
/// when a new owner takes over a crashed capture and appends to its file.
///
/// # Errors
/// Fails when the read fails.
pub async fn in_progress_recording_for_timer(
    db: &Database,
    timer_id: &str,
) -> Result<Option<(Uuid, String)>, ServiceError> {
    let row: Option<(String, String)> = sql::query_as(
        r#"SELECT "Id","Path" FROM "FerrofinLiveTvRecordings"
           WHERE "TimerId" = ?1 AND "Status" = 'InProgress'
           ORDER BY "DateCreated" DESC LIMIT 1"#,
    )
    .bind(timer_id)
    .fetch_optional(db.pool())
    .await
    .map_err(db_err)?;
    Ok(row.and_then(|(id, path)| {
        Uuid::parse_str(&id)
            .ok()
            .filter(|_| !path.trim().is_empty())
            .map(|id| (id, path))
    }))
}

/// Reopens an existing recording row for a takeover capture: resets its
/// `Status` to `InProgress` and its `Path`, while keeping its id, start date
/// and creation time.
///
/// # Errors
/// Fails when the write fails.
pub async fn reopen_recording(
    db: &Database,
    recording_id: Uuid,
    path: &std::path::Path,
) -> Result<(), ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    reopen_recording_on(&mut conn, recording_id, path).await
}

/// [`reopen_recording`] inside an existing connection/transaction.
///
/// # Errors
/// As [`reopen_recording`].
pub async fn reopen_recording_on(
    conn: &mut Conn<'_>,
    recording_id: Uuid,
    path: &std::path::Path,
) -> Result<(), ServiceError> {
    sql::query(
        r#"UPDATE "FerrofinLiveTvRecordings"
              SET "Status" = 'InProgress', "Path" = ?2
            WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(recording_id))
    .bind(path.display().to_string())
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Deletes every recording row of the timer `timer_id`.
///
/// # Errors
///
/// Fails when the write fails.
pub async fn delete_timer_recordings(db: &Database, timer_id: &str) -> Result<(), ServiceError> {
    sql::query(r#"DELETE FROM "FerrofinLiveTvRecordings" WHERE "TimerId" = ?1"#)
        .bind(timer_id)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Deletes the finished recordings whose file is `path` or under it. A capture
/// in progress keeps its row, and a blank or root `path` names nothing: it
/// would otherwise match every recording.
///
/// # Errors
///
/// Fails when the write fails.
pub async fn delete_recordings_at(db: &Database, path: &str) -> Result<(), ServiceError> {
    let path = path.trim_end_matches('/');
    if path.trim().is_empty() {
        return Ok(());
    }
    sql::query(
        r#"DELETE FROM "FerrofinLiveTvRecordings"
           WHERE "Status" <> 'InProgress'
             AND ("Path" = ?1 OR substr("Path", 1, length(?2)) = ?2)"#,
    )
    .bind(path)
    .bind(format!("{path}/"))
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    Ok(())
}

/// One recording by id, or `None` when unknown.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn recording_row(
    db: &Database,
    recording_id: Uuid,
) -> Result<Option<RecordingRow>, ServiceError> {
    let mut qb = QueryBuilder::new(RECORDING_SELECT);
    qb.push(r#" WHERE r."Id" = "#)
        .push_bind(guid_to_db(recording_id));
    qb.build_query_as()
        .fetch_optional(db.pool())
        .await
        .map_err(db_err)
}

/// The recordings a query selects, newest capture first.
///
/// Port of the filters `LiveTvManager.GetRecordingsAsync` applies:
/// in-progress/status, channel, series timer and the programme kind flags.
///
/// # Errors
///
/// Fails when the read fails.
pub async fn recording_rows(
    db: &Database,
    query: &RecordingQuery,
) -> Result<Vec<RecordingRow>, ServiceError> {
    let mut qb = QueryBuilder::new(RECORDING_SELECT);
    let mut first = true;
    let mut separator = |qb: &mut QueryBuilder<'_>| {
        qb.push(if first { " WHERE " } else { " AND " });
        first = false;
    };

    if let Some(in_progress) = query.is_in_progress {
        separator(&mut qb);
        qb.push(if in_progress {
            r#"r."Status" = 'InProgress'"#
        } else {
            r#"r."Status" <> 'InProgress'"#
        });
    }
    if let Some(status) = query.status {
        separator(&mut qb);
        qb.push(r#"r."Status" = "#).push_bind(status_name(status));
    }
    if let Some(channel_id) = query
        .channel_id
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .and_then(|c| Uuid::parse_str(c).ok())
    {
        separator(&mut qb);
        qb.push(r#"r."ChannelId" = "#)
            .push_bind(guid_to_db(channel_id));
    }
    if let Some(series_timer_id) = query
        .series_timer_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        separator(&mut qb);
        qb.push(r#"r."SeriesTimerId" = "#)
            .push_bind(series_timer_id.to_owned());
    }
    for (wanted, column) in [
        (query.is_movie, r#"r."IsMovie""#),
        (query.is_series, r#"r."IsSeries""#),
        (query.is_news, r#"r."IsNews""#),
        (query.is_kids, r#"r."IsKids""#),
        (query.is_sports, r#"r."IsSports""#),
    ] {
        if let Some(wanted) = wanted {
            separator(&mut qb);
            qb.push(column).push(" = ").push_bind(wanted);
        }
    }

    // Newest first: a client polling a running capture wants it at the top.
    qb.push(r#" ORDER BY COALESCE(r."DateCreated", r."StartDate") DESC, r."Name""#);
    qb.build_query_as()
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// The `RecordingStatus` name a row stores.
///
/// Port of `RecordingStatus.ToString()`, which is what the wire and the column
/// both carry.
#[must_use]
pub fn status_name(status: RecordingStatus) -> String {
    status.json_name().into_owned()
}

/// Fault-injection helpers for the manager's timer tests (they live here so
/// the raw SQL stays inside the repository boundary).
#[cfg(test)]
#[allow(clippy::missing_errors_doc)] // test helpers; every error is "the write failed"
pub mod test_support {
    use super::{Database, db_err};
    use ferrofin_db::sql;
    use ferrofin_traits::error::ServiceError;

    /// Hides (or restores) the timers table by renaming it, so a timer read
    /// fails with the pool still open.
    pub async fn set_timers_table_hidden(db: &Database, hidden: bool) {
        let sql = if hidden {
            r#"ALTER TABLE "FerrofinLiveTvTimers" RENAME TO "HiddenTimers""#
        } else {
            r#"ALTER TABLE "HiddenTimers" RENAME TO "FerrofinLiveTvTimers""#
        };
        ferrofin_db::test_support::writes::run_ddl(db, sql).await;
    }

    /// Overwrites a stored timer's `Data` with JSON that no longer parses.
    pub async fn corrupt_timer_data(db: &Database, id: &str) -> Result<(), ServiceError> {
        sql::query(r#"UPDATE "FerrofinLiveTvTimers" SET "Data" = '{' WHERE "Id" = ?1"#)
            .bind(id)
            .execute(db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// Overwrites a stored series timer's `Data` with JSON that no longer parses.
    pub async fn corrupt_series_timer_data(db: &Database, id: &str) -> Result<(), ServiceError> {
        sql::query(r#"UPDATE "FerrofinLiveTvSeriesTimers" SET "Data" = '{' WHERE "Id" = ?1"#)
            .bind(id)
            .execute(db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }
}
