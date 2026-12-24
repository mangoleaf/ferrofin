//! The SQLite [`IntroSkipperStore`]: the Intro Skipper's own tier in
//! Ferrofin-owned tables — per-season state
//! (`FerrofinIntroSkipperSeasonStates`, migration 0038, and
//! `FerrofinIntroSkipperSeasonOverrides`, migration 0058), each item's
//! analysis records (`FerrofinIntroSkipperAnalyzedItems`, 0064), segments
//! (`FerrofinIntroSkipperSegments`, their `Source` from 0057), the deleted
//! automatic ones (`FerrofinIntroSkipperTombstones`, 0057) and disabled
//! episodes (`FerrofinIntroSkipperDisabledEpisodes`, migration 0037), and the
//! projection journal of their publishing (`FerrofinIntroSkipperProjectionQueue`
//! and `FerrofinIntroSkipperProjectionOperations`, migration 0061), which every
//! write that changes what an item serves fills in its own transaction. Port of the
//! plugin's `Plugin.cs` database methods; analysis writes go through
//! [`IntroSkipperStore::change_segments`] with
//! [`ferrofin_traits::intro_skipper::plan_automatic`], shared with the
//! in-memory store.

use std::collections::{BTreeMap, HashMap, HashSet};

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_model::intro_skipper::{AnalysisMode, AnalyzerAction, SegmentSource};
use ferrofin_model::json::enums::JsonEnum as _;
use ferrofin_model::media_segments::MediaSegmentType;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{
    AnalysisRecord, IntroSkipperStore, ItemRows, KeepConfirmation, ProjectionWork, PublishedDelete,
    SEGMENT_COMPARISON_EPSILON, SeasonOverrides, SeasonState, SegmentChange, StoredSegment,
};
use uuid::Uuid;

use crate::db_error::db_err;

/// The database-backed [`IntroSkipperStore`].
#[derive(Clone)]
pub struct FerrofinIntroSkipperStore {
    db: Database,
}

impl std::fmt::Debug for FerrofinIntroSkipperStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinIntroSkipperStore")
            .finish_non_exhaustive()
    }
}

impl FerrofinIntroSkipperStore {
    /// A store over `db`.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }
}

/// A `FerrofinIntroSkipperSegments` (or `FerrofinIntroSkipperTombstones`) row.
type SegmentRow = (String, i32, f64, f64, bool, i32, String);

/// The `FerrofinMeta` key recording that the plugin-wide preview choice was
/// copied into the seasons (upstream's `preview-from-credits-end-migrated`).
const PREVIEW_SETTING_MIGRATED: &str = "intro_skipper_preview_from_credits_end_migrated";

/// The `FerrofinMeta` key of Intro Skipper's re-check request (upstream's
/// `PluginMetadata` key `analysis-recheck-request`).
const RECHECK_REQUEST_KEY: &str = "intro_skipper_analysis_recheck_request";

/// The columns [`SegmentRow`] reads.
const SEGMENT_COLUMNS: &str =
    r#""ItemId", "Type", "Start", "End", "IsUserProvided", "Source", "ConfigHash""#;

/// The columns [`SegmentRow`] reads from a tombstone, which is never a
/// user's. `FALSE`, not `0`: PostgreSQL reads a `bool` only from a boolean.
const TOMBSTONE_COLUMNS: &str =
    r#""ItemId", "Type", "Start", "End", FALSE, "Source", "ConfigHash""#;

/// A row whose `ItemId` is not a GUID is skipped (with a warning) rather than
/// read as the nil id. `IsUserProvided` says a user entered it, whatever its
/// `Source`: the version before 0057 stores a user's with `Source` 0.
fn to_segment(
    (item_id, mode, start, end, is_user_provided, source, config_hash): SegmentRow,
) -> Option<StoredSegment> {
    let Ok(id) = Uuid::parse_str(&item_id) else {
        tracing::warn!(
            item_id,
            "intro skipper: a stored segment's item id is not a GUID"
        );
        return None;
    };
    Some(StoredSegment {
        item_id: id,
        mode: AnalysisMode::from_discriminant(mode),
        start,
        end,
        is_user_provided,
        source: if is_user_provided {
            SegmentSource::User
        } else {
            SegmentSource::from_discriminant(source)
        },
        config_hash,
    })
}

/// The rows of one item's mode (`?1`, `?2`), only those within the epsilon
/// `?6` of the range `?4`–`?5` when `?3`, a `bool`, says a range is given.
const RANGE_MATCH: &str = r#""ItemId" = ?1 AND "Type" = ?2
    AND (NOT ?3 OR (abs("Start" - ?4) <= ?6 AND abs("End" - ?5) <= ?6))"#;

/// Rows of one item, mode and range in two tables `a` and `b`.
const SAME_RANGE: &str = r#"b."ItemId" = a."ItemId" AND b."Type" = a."Type"
    AND abs(b."Start" - a."Start") <= ?1 AND abs(b."End" - a."End") <= ?1"#;

/// A segment or tombstone row whose columns cannot be read as their types.
const UNREADABLE: &str = r#"typeof("ItemId") <> 'text' OR typeof("Type") <> 'integer'
    OR typeof("Start") NOT IN ('integer', 'real') OR typeof("End") NOT IN ('integer', 'real')
    OR typeof("Source") <> 'integer' OR typeof("ConfigHash") <> 'text'"#;

/// A stored JSON id list (an unreadable one reads as empty, so the episodes
/// are simply analysed again).
fn id_set(json: &str) -> HashSet<Uuid> {
    serde_json::from_str::<Vec<String>>(json)
        .unwrap_or_default()
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect()
}

/// Inserts `segment` as a new row; a user's is stored with `Source` User.
async fn insert_segment(
    conn: &mut sql::Conn<'_>,
    segment: &StoredSegment,
) -> Result<(), ServiceError> {
    let source = if segment.is_user_provided {
        SegmentSource::User
    } else {
        segment.source
    };
    sql::query(
        r#"INSERT INTO "FerrofinIntroSkipperSegments"
           ("ItemId", "Type", "Start", "End", "IsUserProvided", "Source", "ConfigHash")
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
    )
    .bind(segment.item_id.to_string())
    .bind(segment.mode.value())
    .bind(segment.start)
    .bind(segment.end)
    .bind(segment.is_user_provided)
    .bind(source.value())
    .bind(&segment.config_hash)
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// [`ferrofin_traits::intro_skipper::belongs_to_pass`] in SQL, `?2` being
/// the pass's mode: a preview derived from the credits is the Credits pass's.
fn of_pass() -> String {
    format!(
        r#"(CASE WHEN "Source" = {derived} THEN ?2 = {credits} ELSE "Type" = ?2 END)"#,
        derived = SegmentSource::CreditsDerived.value(),
        credits = AnalysisMode::Credits.value(),
    )
}

/// Deletes the items' (`ids`, [`json_ids`]) records of `mode`, or of every
/// mode, in the caller's transaction (12.0's `ClearItemAnalysisCoreAsync`):
/// the next pass analyses them again.
async fn clear_records(
    conn: &mut sql::Conn<'_>,
    ids: &str,
    mode: Option<AnalysisMode>,
) -> Result<(), ServiceError> {
    sql::query(
        r#"DELETE FROM "FerrofinIntroSkipperAnalyzedItems"
           WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND (?2 IS NULL OR "Type" = ?2)"#,
    )
    .bind(ids)
    .bind(mode.map(AnalysisMode::value))
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Journals the items' publishing (`ids`, [`json_ids`]) in the caller's
/// transaction (12.0's `EnqueueProjectionsAsync`): a new marker, or one whose
/// version is raised and due now (a backoff is superseded; the attempt count
/// and failure stay until a publish succeeds).
async fn enqueue(conn: &mut sql::Conn<'_>, ids: &str) -> Result<(), ServiceError> {
    sql::query(
        r#"INSERT INTO "FerrofinIntroSkipperProjectionQueue" ("ItemId", "Version")
           SELECT DISTINCT lower(value), 1 FROM json_each(?1) WHERE true
           ON CONFLICT ("ItemId") DO UPDATE SET "Version" = "Version" + 1, "NextAttemptAt" = NULL"#,
    )
    .bind(ids)
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// A `FerrofinIntroSkipperProjectionOperations` row, each column `None` when
/// it is not of its type.
type OperationRow = (i64, Option<String>, Option<i32>, Option<i64>, Option<i64>);

/// An item's journaled deletes, by journal id, in order: `None` for one that
/// cannot be read (retired with the item's next publish, never applied).
async fn read_operations(
    conn: &mut sql::Conn<'_>,
    item_id: Uuid,
) -> Result<Vec<(i64, Option<PublishedDelete>)>, ServiceError> {
    let rows: Vec<OperationRow> = sql::query_as(
        r#"SELECT "Id",
                  CASE WHEN typeof("SegmentId") = 'text' THEN "SegmentId" END,
                  CASE WHEN typeof("Type") = 'integer' THEN "Type" END,
                  CASE WHEN typeof("StartTicks") = 'integer' THEN "StartTicks" END,
                  CASE WHEN typeof("EndTicks") = 'integer' THEN "EndTicks" END
           FROM "FerrofinIntroSkipperProjectionOperations" WHERE "ItemId" = ?1 ORDER BY "Id""#,
    )
    .bind(item_id.to_string())
    .fetch_all(conn)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(|(id, segment, kind, start, end)| {
            let delete = (|| {
                Some(PublishedDelete {
                    id: Uuid::parse_str(&segment?).ok()?,
                    kind: MediaSegmentType::from_json_value(kind?),
                    start: start?,
                    end: end?,
                })
            })();
            (id, delete)
        })
        .collect())
}

/// The item's segments and tombstones, read on `conn`.
async fn read_item_rows(conn: &mut sql::Conn<'_>, item_id: Uuid) -> Result<ItemRows, ServiceError> {
    let mut read = async |table: &str, columns: &str| {
        let rows: Vec<SegmentRow> = sql::query_as(sql::AssertSqlSafe(format!(
            r#"SELECT {columns} FROM "{table}" WHERE "ItemId" = ?1"#
        )))
        .bind(item_id.to_string())
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        Ok::<Vec<StoredSegment>, ServiceError>(rows.into_iter().filter_map(to_segment).collect())
    };
    let segments = read("FerrofinIntroSkipperSegments", SEGMENT_COLUMNS).await?;
    let tombstones = read("FerrofinIntroSkipperTombstones", TOMBSTONE_COLUMNS).await?;
    let unpublished = read_operations(conn, item_id)
        .await?
        .into_iter()
        .filter_map(|(_, delete)| delete)
        .collect();
    Ok(ItemRows {
        segments,
        tombstones,
        unpublished,
    })
}

/// Runs `sql`, whose `WHERE` is [`RANGE_MATCH`], for each segment's item,
/// mode and range.
async fn for_each_range(
    conn: &mut sql::Conn<'_>,
    sql: &str,
    segments: &[StoredSegment],
) -> Result<(), ServiceError> {
    for segment in segments {
        sql::query(sql::AssertSqlSafe(sql.to_owned()))
            .bind(segment.item_id.to_string())
            .bind(segment.mode.value())
            .bind(true)
            .bind(segment.start)
            .bind(segment.end)
            .bind(SEGMENT_COMPARISON_EPSILON)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// `ids` as a JSON array for `json_each`.
fn json_ids(ids: &[Uuid]) -> Result<String, ServiceError> {
    let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    serde_json::to_string(&ids).map_err(|e| ServiceError::backend(e.to_string()))
}

#[async_trait]
impl IntroSkipperStore for FerrofinIntroSkipperStore {
    async fn analyzer_actions(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, AnalyzerAction>, ServiceError> {
        let rows: Vec<(i32, i32)> = sql::query_as(
            r#"SELECT "Type", "Action" FROM "FerrofinIntroSkipperSeasonStates"
               WHERE "SeasonId" = ?1"#,
        )
        .bind(season_id.to_string())
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        // Any stored integer round-trips: C# keeps undefined enum values too.
        Ok(rows
            .into_iter()
            .map(|(mode, action)| {
                (
                    AnalysisMode::from_discriminant(mode),
                    AnalyzerAction::from_discriminant(action),
                )
            })
            .collect())
    }

    async fn set_analyzer_actions(
        &self,
        season_id: Uuid,
        actions: &[(AnalysisMode, AnalyzerAction)],
    ) -> Result<(), ServiceError> {
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for (mode, action) in actions {
            sql::query(
                r#"INSERT INTO "FerrofinIntroSkipperSeasonStates" ("SeasonId", "Type", "Action")
                   VALUES (?1, ?2, ?3)
                   ON CONFLICT ("SeasonId", "Type") DO UPDATE SET "Action" = excluded."Action""#,
            )
            .bind(season_id.to_string())
            .bind(mode.value())
            .bind(action.value())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn retain_seasons(&self, season_ids: &[Uuid]) -> Result<(), ServiceError> {
        let ids = json_ids(season_ids)?;
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for table in [
            "FerrofinIntroSkipperSeasonStates",
            "FerrofinIntroSkipperSeasonOverrides",
            "FerrofinIntroSkipperDisabledEpisodes",
        ] {
            sql::query(sql::AssertSqlSafe(format!(
                r#"DELETE FROM "{table}" WHERE "SeasonId" NOT IN (SELECT value FROM json_each(?1))"#
            )))
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn analysis_overrides(&self, season_id: Uuid) -> Result<SeasonOverrides, ServiceError> {
        // One row whether or not the season has one, as upstream's
        // `LEFT JOIN` from `(SELECT 1)`.
        let row: (
            Option<i32>,
            Option<i32>,
            Option<bool>,
            bool,
            Option<bool>,
            Option<bool>,
        ) = sql::query_as(
            r#"SELECT o."AnalysisPercent", o."AnalysisLengthLimit",
                          COALESCE(o."PreviewFromCreditsEnd",
                                   CASE WHEN EXISTS (SELECT 1 FROM "FerrofinMeta" WHERE "Key" = ?2)
                                        THEN 0 END),
                          COALESCE(o."PreviewFromCreditsEndRecommended", 0),
                          o."SubtitleRecapDetection", o."SubtitlePreviewDetection"
                   FROM (SELECT 1) AS one
                   LEFT JOIN "FerrofinIntroSkipperSeasonOverrides" AS o ON o."SeasonId" = ?1"#,
        )
        .bind(season_id.to_string())
        .bind(PREVIEW_SETTING_MIGRATED)
        .fetch_one(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(SeasonOverrides {
            analysis_percent: row.0,
            analysis_length_limit: row.1,
            preview_from_credits_end: row.2,
            preview_from_credits_end_recommended: row.3,
            subtitle_recap_detection: row.4,
            subtitle_preview_detection: row.5,
        })
    }

    async fn set_analysis_overrides(
        &self,
        season_id: Uuid,
        overrides: &SeasonOverrides,
    ) -> Result<(), ServiceError> {
        let sql = if overrides.analysis_percent.is_none()
            && overrides.analysis_length_limit.is_none()
            && overrides.preview_from_credits_end.is_none()
            && overrides.subtitle_recap_detection.is_none()
            && overrides.subtitle_preview_detection.is_none()
        {
            r#"UPDATE "FerrofinIntroSkipperSeasonOverrides"
               SET "AnalysisPercent" = NULL, "AnalysisLengthLimit" = NULL,
                   "SubtitleRecapDetection" = NULL, "SubtitlePreviewDetection" = NULL
               WHERE "SeasonId" = ?1"#
        } else {
            r#"INSERT INTO "FerrofinIntroSkipperSeasonOverrides"
                   ("SeasonId", "AnalysisPercent", "AnalysisLengthLimit", "PreviewFromCreditsEnd",
                    "SubtitleRecapDetection", "SubtitlePreviewDetection")
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)
               ON CONFLICT ("SeasonId") DO UPDATE SET
                   "AnalysisPercent" = excluded."AnalysisPercent",
                   "AnalysisLengthLimit" = excluded."AnalysisLengthLimit",
                   "PreviewFromCreditsEnd" = COALESCE(excluded."PreviewFromCreditsEnd",
                       "FerrofinIntroSkipperSeasonOverrides"."PreviewFromCreditsEnd"),
                   "SubtitleRecapDetection" = excluded."SubtitleRecapDetection",
                   "SubtitlePreviewDetection" = excluded."SubtitlePreviewDetection""#
        };
        sql::query(sql)
            .bind(season_id.to_string())
            .bind(overrides.analysis_percent)
            .bind(overrides.analysis_length_limit)
            .bind(overrides.preview_from_credits_end)
            .bind(overrides.subtitle_recap_detection)
            .bind(overrides.subtitle_preview_detection)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_preview_recommendation(
        &self,
        season_id: Uuid,
        recommended: bool,
    ) -> Result<(), ServiceError> {
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperSeasonOverrides"
                   ("SeasonId", "PreviewFromCreditsEndRecommended")
               VALUES (?1, ?2)
               ON CONFLICT ("SeasonId") DO UPDATE SET
                   "PreviewFromCreditsEndRecommended" = excluded."PreviewFromCreditsEndRecommended""#,
        )
        .bind(season_id.to_string())
        .bind(recommended)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn preview_setting_migrated(&self) -> Result<bool, ServiceError> {
        sql::query_scalar(r#"SELECT EXISTS (SELECT 1 FROM "FerrofinMeta" WHERE "Key" = ?1)"#)
            .bind(PREVIEW_SETTING_MIGRATED)
            .fetch_one(self.db.pool())
            .await
            .map_err(db_err)
    }

    async fn complete_preview_setting_migration(
        &self,
        enabled: &[Uuid],
    ) -> Result<(), ServiceError> {
        let ids = json_ids(enabled)?;
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // A choice saved meanwhile (or by an earlier run) is kept.
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperSeasonOverrides" ("SeasonId", "PreviewFromCreditsEnd")
               SELECT DISTINCT value, 1 FROM json_each(?1) WHERE true
               ON CONFLICT ("SeasonId") DO UPDATE SET "PreviewFromCreditsEnd" = 1
               WHERE "FerrofinIntroSkipperSeasonOverrides"."PreviewFromCreditsEnd" IS NULL"#,
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sql::query(
            r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, '1')
               ON CONFLICT ("Key") DO UPDATE SET "Value" = excluded."Value""#,
        )
        .bind(PREVIEW_SETTING_MIGRATED)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn segments(&self, item_id: Uuid) -> Result<Vec<StoredSegment>, ServiceError> {
        let rows: Vec<SegmentRow> = sql::query_as(sql::AssertSqlSafe(format!(
            r#"SELECT {SEGMENT_COLUMNS} FROM "FerrofinIntroSkipperSegments" WHERE "ItemId" = ?1"#
        )))
        .bind(item_id.to_string())
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().filter_map(to_segment).collect())
    }

    async fn item_rows(&self, item_id: Uuid) -> Result<ItemRows, ServiceError> {
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        read_item_rows(&mut conn, item_id).await
    }

    async fn change_segments(
        &self,
        item_id: Uuid,
        plan: &(dyn for<'r> Fn(&'r ItemRows) -> SegmentChange + Send + Sync),
    ) -> Result<ItemRows, ServiceError> {
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let rows = read_item_rows(&mut tx, item_id).await?;
        let change = plan(&rows);
        // A tombstone keeps its row's id, which AUTOINCREMENT never hands out again.
        for_each_range(
            &mut tx,
            &format!(
                r#"INSERT INTO "FerrofinIntroSkipperTombstones"
                   ("Id", "ItemId", "Type", "Start", "End", "Source", "ConfigHash")
                   SELECT "Id", "ItemId", "Type", "Start", "End", "Source", "ConfigHash"
                   FROM "FerrofinIntroSkipperSegments" WHERE {RANGE_MATCH} AND "IsUserProvided" = 0"#
            ),
            &change.tombstone,
        )
        .await?;
        // Rows match by item, mode and range within the epsilon, as the plan
        // matched them; it never holds two rows that close.
        let delete = format!(r#"DELETE FROM "FerrofinIntroSkipperSegments" WHERE {RANGE_MATCH}"#);
        for_each_range(&mut tx, &delete, &change.tombstone).await?;
        for_each_range(&mut tx, &delete, &change.remove).await?;
        for_each_range(
            &mut tx,
            &format!(r#"DELETE FROM "FerrofinIntroSkipperTombstones" WHERE {RANGE_MATCH}"#),
            &change.drop_tombstones,
        )
        .await?;
        for segment in &change.insert {
            insert_segment(&mut tx, segment).await?;
        }
        // 12.0's `JournalExternalDeleteAsync`: one delete per published shape.
        for delete in &change.unpublish {
            sql::query(
                r#"INSERT INTO "FerrofinIntroSkipperProjectionOperations"
                   ("ItemId", "SegmentId", "Type", "StartTicks", "EndTicks")
                   SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS (
                       SELECT 1 FROM "FerrofinIntroSkipperProjectionOperations"
                       WHERE "ItemId" = ?1 AND "SegmentId" = ?2 AND "Type" = ?3
                         AND "StartTicks" = ?4 AND "EndTicks" = ?5)"#,
            )
            .bind(item_id.to_string())
            .bind(delete.id.to_string())
            .bind(delete.kind.json_value())
            .bind(delete.start)
            .bind(delete.end)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        if change.republish {
            enqueue(&mut tx, &json_ids(&[item_id])?).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(rows)
    }

    async fn projection_work(&self, item_id: Uuid) -> Result<Option<ProjectionWork>, ServiceError> {
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        let marker: Option<(i64, i64, Option<i64>, Option<String>)> = sql::query_as(
            r#"SELECT "Version", "AttemptCount", "NextAttemptAt", "Failure"
               FROM "FerrofinIntroSkipperProjectionQueue" WHERE "ItemId" = ?1"#,
        )
        .bind(item_id.to_string())
        .fetch_optional(&mut conn)
        .await
        .map_err(db_err)?;
        let Some((version, attempts, next_attempt, failure)) = marker else {
            return Ok(None);
        };
        let operations = read_operations(&mut conn, item_id).await?;
        // Logged where it is dropped: the publish that read it retires it.
        for (id, _) in operations.iter().filter(|(_, delete)| delete.is_none()) {
            tracing::warn!(operation = id, %item_id, "intro skipper: a journaled delete of a published segment cannot be read; it is dropped");
        }
        Ok(Some(ProjectionWork {
            version,
            attempts,
            next_attempt,
            failure,
            deletes: operations.iter().filter_map(|(_, d)| *d).collect(),
            operations: operations.into_iter().map(|(id, _)| id).collect(),
        }))
    }

    async fn complete_projection(
        &self,
        item_id: Uuid,
        version: i64,
        operations: &[i64],
    ) -> Result<bool, ServiceError> {
        // Two statements, as 12.0's: a crash between them leaves the marker,
        // which costs one more publish.
        if !operations.is_empty() {
            let ids = serde_json::to_string(operations)
                .map_err(|e| ServiceError::backend(e.to_string()))?;
            sql::query(
                r#"DELETE FROM "FerrofinIntroSkipperProjectionOperations"
                   WHERE "ItemId" = ?1 AND "Id" IN (SELECT CAST(value AS BIGINT) FROM json_each(?2))"#,
            )
            .bind(item_id.to_string())
            .bind(ids)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        }
        let retired = sql::query(
            r#"DELETE FROM "FerrofinIntroSkipperProjectionQueue" WHERE "ItemId" = ?1 AND "Version" = ?2"#,
        )
        .bind(item_id.to_string())
        .bind(version)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(retired.rows_affected() > 0)
    }

    async fn record_projection_failure(
        &self,
        item_id: Uuid,
        version: i64,
        next_attempt: i64,
        failure: &str,
    ) -> Result<(), ServiceError> {
        sql::query(
            r#"UPDATE "FerrofinIntroSkipperProjectionQueue"
               SET "AttemptCount" = "AttemptCount" + 1, "NextAttemptAt" = ?3, "Failure" = ?4
               WHERE "ItemId" = ?1 AND "Version" = ?2"#,
        )
        .bind(item_id.to_string())
        .bind(version)
        .bind(next_attempt)
        .bind(failure)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn projection_items(&self, due: Option<i64>) -> Result<Vec<Uuid>, ServiceError> {
        let rows: Vec<(String,)> = sql::query_as(
            r#"SELECT "ItemId" FROM "FerrofinIntroSkipperProjectionQueue"
               WHERE ?1 IS NULL OR "NextAttemptAt" IS NULL OR "NextAttemptAt" <= ?1
               ORDER BY "ItemId""#,
        )
        .bind(due)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        let mut ids = Vec::with_capacity(rows.len());
        for (id,) in rows {
            if let Ok(item_id) = Uuid::parse_str(&id) {
                ids.push(item_id);
            } else {
                // Nothing can publish it: logged once, and dropped.
                tracing::warn!(
                    item_id = id,
                    "intro skipper: a journaled publish names no item; it is dropped"
                );
                sql::query(
                    r#"DELETE FROM "FerrofinIntroSkipperProjectionQueue" WHERE "ItemId" = ?1"#,
                )
                .bind(&id)
                .execute(self.db.writer())
                .await
                .map_err(db_err)?;
            }
        }
        Ok(ids)
    }

    async fn segments_of(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<StoredSegment>>, ServiceError> {
        let rows: Vec<SegmentRow> = sql::query_as(sql::AssertSqlSafe(format!(
            r#"SELECT {SEGMENT_COLUMNS} FROM "FerrofinIntroSkipperSegments"
               WHERE "ItemId" IN (SELECT value FROM json_each(?1))
                 AND "End" > 0 AND "End" > "Start""#
        )))
        .bind(json_ids(item_ids)?)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        let mut by_item: HashMap<Uuid, Vec<StoredSegment>> = HashMap::new();
        for segment in rows.into_iter().filter_map(to_segment) {
            by_item.entry(segment.item_id).or_default().push(segment);
        }
        Ok(by_item)
    }

    async fn segments_unless_excluded(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<StoredSegment>, ServiceError> {
        let rows: Vec<SegmentRow> = sql::query_as(sql::AssertSqlSafe(format!(
            r#"SELECT {SEGMENT_COLUMNS} FROM "FerrofinIntroSkipperSegments"
               WHERE "ItemId" = ?1 AND ("IsUserProvided" <> 0 OR NOT EXISTS (
                   SELECT 1 FROM "FerrofinIntroSkipperDisabledEpisodes" WHERE "EpisodeId" = ?1))"#
        )))
        .bind(item_id.to_string())
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().filter_map(to_segment).collect())
    }

    async fn delete_timestamp(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        range: Option<(f64, f64)>,
    ) -> Result<u64, ServiceError> {
        if range.is_none() && mode == AnalysisMode::Commercial {
            return Ok(0);
        }
        let (start, end) = range.unwrap_or_default();
        // One transaction: an analysed segment is never gone without its
        // tombstone. The tombstone keeps the row's id.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // The count is the DELETE's, the second statement.
        let mut deleted = 0;
        for sql in [
            format!(
                r#"INSERT INTO "FerrofinIntroSkipperTombstones"
                   ("Id", "ItemId", "Type", "Start", "End", "Source", "ConfigHash")
                   SELECT "Id", "ItemId", "Type", "Start", "End", "Source", "ConfigHash"
                   FROM "FerrofinIntroSkipperSegments" WHERE {RANGE_MATCH} AND "IsUserProvided" = 0"#
            ),
            format!(r#"DELETE FROM "FerrofinIntroSkipperSegments" WHERE {RANGE_MATCH}"#),
        ] {
            deleted = sql::query(sql::AssertSqlSafe(sql))
                .bind(item_id.to_string())
                .bind(mode.value())
                .bind(range.is_some())
                .bind(start)
                .bind(end)
                .bind(SEGMENT_COMPARISON_EPSILON)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();
        }
        if deleted > 0 {
            enqueue(&mut tx, &json_ids(&[item_id])?).await?;
        }
        if deleted > 0 && mode == AnalysisMode::Credits {
            clear_records(&mut tx, &json_ids(&[item_id])?, Some(AnalysisMode::Preview)).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(deleted)
    }

    async fn delete_mode(
        &self,
        mode: AnalysisMode,
        erase_tombstones: bool,
    ) -> Result<Vec<Uuid>, ServiceError> {
        // One transaction: an erased mode is never left recorded as analysed,
        // which would settle its items as having no segments.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // Every item holding a row of the mode, kept ones too, so a stale
        // publish of the mode converges.
        let held: Option<String> = sql::query_scalar(
            r#"SELECT json_group_array(DISTINCT "ItemId") FROM (
                   SELECT "ItemId" FROM "FerrofinIntroSkipperSegments" WHERE "Type" = ?1
                   UNION ALL SELECT "ItemId" FROM "FerrofinIntroSkipperTombstones" WHERE "Type" = ?1)"#,
        )
        .bind(mode.value())
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        // Only the credits pass makes a derived row again, so its items'
        // Credits reopen too, a kept tombstone's included.
        let derived: Option<String> = sql::query_scalar(
            r#"SELECT json_group_array(DISTINCT "ItemId") FROM (
                   SELECT "ItemId" FROM "FerrofinIntroSkipperSegments" WHERE "Type" = ?1 AND "Source" = ?2
                   UNION ALL SELECT "ItemId" FROM "FerrofinIntroSkipperTombstones" WHERE "Type" = ?1 AND "Source" = ?2)"#,
        )
        .bind(mode.value())
        .bind(SegmentSource::CreditsDerived.value())
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        enqueue(&mut tx, held.as_deref().unwrap_or("[]")).await?;
        sql::query(
            r#"DELETE FROM "FerrofinIntroSkipperSegments" WHERE "Type" = ?1 AND "IsUserProvided" = 0"#,
        )
        .bind(mode.value())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if erase_tombstones {
            sql::query(r#"DELETE FROM "FerrofinIntroSkipperTombstones" WHERE "Type" = ?1"#)
                .bind(mode.value())
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        sql::query(r#"DELETE FROM "FerrofinIntroSkipperAnalyzedItems" WHERE "Type" = ?1"#)
            .bind(mode.value())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let derived = derived.as_deref().unwrap_or("[]");
        clear_records(&mut tx, derived, Some(AnalysisMode::Credits)).await?;
        let kept: Vec<(String,)> = sql::query_as(
            r#"SELECT DISTINCT "ItemId" FROM "FerrofinIntroSkipperSegments" WHERE "Type" = ?1"#,
        )
        .bind(mode.value())
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(kept
            .into_iter()
            .filter_map(|(id,)| Uuid::parse_str(&id).ok())
            .collect())
    }

    async fn delete_items(&self, item_ids: &[Uuid]) -> Result<u64, ServiceError> {
        let ids = json_ids(item_ids)?;
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let mut removed = 0;
        for table in [
            "FerrofinIntroSkipperSegments",
            "FerrofinIntroSkipperTombstones",
        ] {
            removed += sql::query(sql::AssertSqlSafe(format!(
                r#"DELETE FROM "{table}" WHERE "ItemId" IN (SELECT value FROM json_each(?1))"#
            )))
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        }
        clear_records(&mut tx, &ids, None).await?;
        enqueue(&mut tx, &ids).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(removed)
    }

    async fn excluded_episodes(&self, season_id: Uuid) -> Result<HashSet<Uuid>, ServiceError> {
        let rows: Vec<(String,)> = sql::query_as(
            r#"SELECT "EpisodeId" FROM "FerrofinIntroSkipperDisabledEpisodes" WHERE "SeasonId" = ?1"#,
        )
        .bind(season_id.to_string())
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id,)| Uuid::parse_str(&id).ok())
            .collect())
    }

    async fn disabled_items(&self, item_ids: &[Uuid]) -> Result<HashSet<Uuid>, ServiceError> {
        let rows: Vec<(String,)> = sql::query_as(
            r#"SELECT DISTINCT "EpisodeId" FROM "FerrofinIntroSkipperDisabledEpisodes"
               WHERE "EpisodeId" IN (SELECT value FROM json_each(?1))"#,
        )
        .bind(json_ids(item_ids)?)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id,)| Uuid::parse_str(&id).ok())
            .collect())
    }

    async fn set_excluded(
        &self,
        season_id: Uuid,
        episode_id: Uuid,
        excluded: bool,
    ) -> Result<bool, ServiceError> {
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let was: bool = sql::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "FerrofinIntroSkipperDisabledEpisodes" WHERE "EpisodeId" = ?1)"#,
        )
        .bind(episode_id.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let query = if excluded {
            sql::query(
                r#"INSERT OR IGNORE INTO "FerrofinIntroSkipperDisabledEpisodes" ("SeasonId", "EpisodeId")
                   VALUES (?1, ?2)"#,
            )
            .bind(season_id.to_string())
        } else {
            // Enabling clears the item under every season.
            sql::query(
                r#"DELETE FROM "FerrofinIntroSkipperDisabledEpisodes" WHERE "EpisodeId" = ?1"#,
            )
        };
        query
            .bind(episode_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        enqueue(&mut tx, &json_ids(&[episode_id])?).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(was != excluded)
    }

    async fn stored_item_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        let rows: Vec<(String,)> = sql::query_as(
            r#"SELECT "ItemId" FROM "FerrofinIntroSkipperSegments"
               UNION SELECT "ItemId" FROM "FerrofinIntroSkipperTombstones"
               UNION SELECT "ItemId" FROM "FerrofinIntroSkipperAnalyzedItems""#,
        )
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id,)| Uuid::parse_str(&id).ok())
            .collect())
    }

    async fn rebuild(&self, force: bool) -> Result<Option<u64>, ServiceError> {
        const SEGMENTS: &str = "FerrofinIntroSkipperSegments";
        const TOMBSTONES: &str = "FerrofinIntroSkipperTombstones";
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let unreadable_segment =
            format!(r#"{UNREADABLE} OR typeof("IsUserProvided") <> 'integer'"#);
        let unreadable: i64 = sql::query_scalar(sql::AssertSqlSafe(format!(
            r#"SELECT (SELECT count(*) FROM "{SEGMENTS}" WHERE {unreadable_segment})
                    + (SELECT count(*) FROM "{TOMBSTONES}" WHERE {UNREADABLE})"#
        )))
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        if unreadable > 0 && !force {
            return Ok(None);
        }
        let mut removed = 0;
        for sql in [
            format!(r#"DELETE FROM "{SEGMENTS}" WHERE {unreadable_segment}"#),
            format!(r#"DELETE FROM "{TOMBSTONES}" WHERE {UNREADABLE}"#),
            format!(r#"DELETE FROM "{SEGMENTS}" WHERE "Start" < 0 OR "End" <= "Start""#),
            format!(r#"DELETE FROM "{TOMBSTONES}" WHERE "Start" < 0 OR "End" <= "Start""#),
        ] {
            removed += sql::query(sql::AssertSqlSafe(sql))
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();
        }
        // Of rows sharing a mode and range: a user's, then a tombstone, then
        // an analysed one, the earliest of equals.
        for sql in [
            format!(
                r#"DELETE FROM "{TOMBSTONES}" AS a
                   WHERE EXISTS (SELECT 1 FROM "{SEGMENTS}" AS b
                                 WHERE {SAME_RANGE} AND b."IsUserProvided" <> 0)
                      OR EXISTS (SELECT 1 FROM "{TOMBSTONES}" AS b
                                 WHERE {SAME_RANGE} AND b."Id" < a."Id")"#
            ),
            format!(
                r#"DELETE FROM "{SEGMENTS}" AS a
                   WHERE EXISTS (SELECT 1 FROM "{SEGMENTS}" AS b
                                 WHERE {SAME_RANGE} AND b."Id" <> a."Id"
                                   AND ((b."IsUserProvided" <> 0) > (a."IsUserProvided" <> 0)
                                     OR ((b."IsUserProvided" <> 0) = (a."IsUserProvided" <> 0)
                                         AND b."Id" < a."Id")))
                      OR (a."IsUserProvided" = 0
                          AND EXISTS (SELECT 1 FROM "{TOMBSTONES}" AS b WHERE {SAME_RANGE}))"#
            ),
        ] {
            removed += sql::query(sql::AssertSqlSafe(sql))
                .bind(SEGMENT_COMPARISON_EPSILON)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();
        }
        tx.commit().await.map_err(db_err)?;
        Ok(Some(removed))
    }
    async fn season_states(
        &self,
        season_id: Uuid,
    ) -> Result<HashMap<AnalysisMode, SeasonState>, ServiceError> {
        let rows: Vec<(i32, i32, String)> = sql::query_as(
            r#"SELECT "Type", "Action", "SettledReanalysisEpisodeIds"
               FROM "FerrofinIntroSkipperSeasonStates" WHERE "SeasonId" = ?1"#,
        )
        .bind(season_id.to_string())
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|(mode, action, settled)| {
                (
                    AnalysisMode::from_discriminant(mode),
                    SeasonState {
                        action: AnalyzerAction::from_discriminant(action),
                        settled_episode_ids: id_set(&settled),
                    },
                )
            })
            .collect())
    }

    async fn analysis_records(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<(Uuid, AnalysisMode), AnalysisRecord>, ServiceError> {
        type Row = (String, i32, String, Option<i64>, Option<String>);
        let rows: Vec<Row> = sql::query_as(
            r#"SELECT "ItemId", "Type", "ConfigHash", "FileVersion", "KeepHash"
               FROM "FerrofinIntroSkipperAnalyzedItems"
               WHERE "ItemId" IN (SELECT value FROM json_each(?1))"#,
        )
        .bind(json_ids(item_ids)?)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, mode, config_hash, file_version, keep_hash)| {
                let record = AnalysisRecord {
                    config_hash,
                    file_version,
                    keep_hash,
                };
                Some((
                    (
                        Uuid::parse_str(&id).ok()?,
                        AnalysisMode::from_discriminant(mode),
                    ),
                    record,
                ))
            })
            .collect())
    }

    async fn mark_analyzed(
        &self,
        mode: AnalysisMode,
        items: &[(Uuid, Option<i64>)],
        config_hash: &str,
        keep_hash: &str,
    ) -> Result<(), ServiceError> {
        if items.is_empty() {
            return Ok(());
        }
        // An item named twice gets its last version. PostgreSQL takes no key twice
        // in one upsert.
        let latest: BTreeMap<String, Option<i64>> = items
            .iter()
            .map(|(id, version)| (id.to_string(), *version))
            .collect();
        // One statement, one transaction: `[[id, version], …]`.
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperAnalyzedItems"
                   ("ItemId", "Type", "ConfigHash", "FileVersion", "KeepHash")
               SELECT json_extract(value, '$[0]'), ?2, ?3, CAST(json_extract(value, '$[1]') AS BIGINT), ?4
               FROM json_each(?1) WHERE true
               ON CONFLICT ("ItemId", "Type") DO UPDATE SET
                   "ConfigHash" = excluded."ConfigHash", "FileVersion" = excluded."FileVersion",
                   "KeepHash" = excluded."KeepHash""#,
        )
        .bind(
            serde_json::to_string(&Vec::from_iter(&latest))
                .map_err(|e| ServiceError::backend(e.to_string()))?,
        )
        .bind(mode.value())
        .bind(config_hash)
        .bind(keep_hash)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn backfill_file_versions(
        &self,
        versions: &HashMap<Uuid, i64>,
    ) -> Result<(), ServiceError> {
        if versions.is_empty() {
            return Ok(());
        }
        let versions: HashMap<String, i64> = versions
            .iter()
            .map(|(id, v)| (id.to_string(), *v))
            .collect();
        sql::query(
            r#"UPDATE "FerrofinIntroSkipperAnalyzedItems"
               SET "FileVersion" = CAST(json_extract(?1, '$."' || "ItemId" || '"') AS BIGINT)
               WHERE "FileVersion" IS NULL AND "ItemId" IN (SELECT key FROM json_each(?1))"#,
        )
        .bind(serde_json::to_string(&versions).map_err(|e| ServiceError::backend(e.to_string()))?)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn confirm_keep_hashes(
        &self,
        confirmations: &[KeepConfirmation],
    ) -> Result<(), ServiceError> {
        if confirmations.is_empty() {
            return Ok(());
        }
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for confirmation in confirmations {
            sql::query(
                r#"UPDATE "FerrofinIntroSkipperAnalyzedItems" SET "KeepHash" = ?4
                   WHERE "Type" = ?1 AND "ConfigHash" = ?2
                     AND "ItemId" IN (SELECT value FROM json_each(?3))"#,
            )
            .bind(confirmation.mode.value())
            .bind(&confirmation.config_hash)
            .bind(json_ids(&confirmation.item_ids)?)
            .bind(&confirmation.keep_hash)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn analysis_recheck_request(&self) -> Result<String, ServiceError> {
        Ok(self
            .db
            .meta_get(RECHECK_REQUEST_KEY)
            .await?
            .unwrap_or_default())
    }

    async fn request_analysis_recheck(&self) -> Result<(), ServiceError> {
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(
            r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, ?2)
               ON CONFLICT ("Key") DO UPDATE SET "Value" = excluded."Value""#,
        )
        .bind(RECHECK_REQUEST_KEY)
        .bind(Uuid::new_v4().simple().to_string())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // An empty keep hash matches none, so a record no pass has confirmed
        // yet is not kept as it stands under the new request either.
        sql::query(
            r#"UPDATE "FerrofinIntroSkipperAnalyzedItems" SET "KeepHash" = ''
               WHERE "KeepHash" IS NULL"#,
        )
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn clear_analysis(
        &self,
        mode: Option<AnalysisMode>,
        item_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        let mut conn = self.db.writer().acquire().await.map_err(db_err)?;
        clear_records(&mut conn, &json_ids(item_ids)?, mode).await
    }

    async fn rearm_analysis(
        &self,
        item_id: Uuid,
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<(), ServiceError> {
        sql::query(
            r#"INSERT OR IGNORE INTO "FerrofinIntroSkipperAnalyzedItems" ("ItemId", "Type", "ConfigHash")
               VALUES (?1, ?2, ?3)"#,
        )
        .bind(item_id.to_string())
        .bind(mode.value())
        .bind(config_hash)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn clean_stale_automatic(
        &self,
        item_ids: &[Uuid],
        mode: AnalysisMode,
        config_hash: &str,
    ) -> Result<u64, ServiceError> {
        // A hashless row (a restored one) makes no staleness claim, and an
        // automatic row beside a user's of its mode is never analysed again
        // (an invalid one there included: no read serves it).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let removed: Vec<(String,)> = sql::query_as(sql::AssertSqlSafe(format!(
            r#"DELETE FROM "FerrofinIntroSkipperSegments" AS s
               WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND {}
                 AND "IsUserProvided" = 0
                 AND (("ConfigHash" <> '' AND "ConfigHash" <> ?3) OR "End" <= 0 OR "End" <= "Start")
                 AND NOT EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSegments" AS u
                                 WHERE u."ItemId" = s."ItemId" AND u."Type" = s."Type"
                                   AND u."IsUserProvided" = 1)
               RETURNING "ItemId""#,
            of_pass()
        )))
        .bind(json_ids(item_ids)?)
        .bind(mode.value())
        .bind(config_hash)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let ids: Vec<&str> = removed.iter().map(|(id,)| id.as_str()).collect();
        enqueue(
            &mut tx,
            &serde_json::to_string(&ids).map_err(|e| ServiceError::backend(e.to_string()))?,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        Ok(removed.len() as u64)
    }

    async fn clear_derived_previews(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = json_ids(item_ids)?;
        // One transaction: an episode never keeps its Preview record without
        // the derived preview, so the next pass can derive or find another.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let cleared: Vec<(String,)> = sql::query_as(
            r#"DELETE FROM "FerrofinIntroSkipperSegments"
               WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND "Type" = ?2
                 AND "IsUserProvided" = 0 AND "Source" = ?3
               RETURNING "ItemId""#,
        )
        .bind(&ids)
        .bind(AnalysisMode::Preview.value())
        .bind(SegmentSource::CreditsDerived.value())
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let mut cleared: Vec<Uuid> = cleared
            .iter()
            .filter_map(|(id,)| Uuid::parse_str(id).ok())
            .collect();
        cleared.sort_unstable();
        cleared.dedup();
        if !cleared.is_empty() {
            clear_records(&mut tx, &json_ids(&cleared)?, Some(AnalysisMode::Preview)).await?;
            enqueue(&mut tx, &json_ids(&cleared)?).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(cleared)
    }

    async fn upgrade_analysis_hash(
        &self,
        mode: AnalysisMode,
        item_ids: &[Uuid],
        previous_hash: &str,
        current_hash: &str,
    ) -> Result<(), ServiceError> {
        if item_ids.is_empty() || previous_hash.is_empty() || previous_hash == current_hash {
            return Ok(());
        }
        let ids = json_ids(item_ids)?;
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // The segments first: only an item whose record still carries the
        // previous hash has its rows re-stamped.
        for sql in [
            format!(
                r#"UPDATE "FerrofinIntroSkipperSegments" SET "ConfigHash" = ?4
                   WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND {}
                     AND "IsUserProvided" = 0 AND "ConfigHash" = ?3
                     AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperAnalyzedItems" AS a
                                 WHERE a."ItemId" = "FerrofinIntroSkipperSegments"."ItemId"
                                   AND a."Type" = ?2 AND a."ConfigHash" = ?3)"#,
                of_pass()
            ),
            r#"UPDATE "FerrofinIntroSkipperAnalyzedItems" SET "ConfigHash" = ?4
               WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND "Type" = ?2
                 AND "ConfigHash" = ?3"#
                .to_owned(),
        ] {
            sql::query(sql::AssertSqlSafe(sql))
                .bind(&ids)
                .bind(mode.value())
                .bind(previous_hash)
                .bind(current_hash)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn record_settled(
        &self,
        season_id: Uuid,
        modes: &[AnalysisMode],
        episode_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        let ids = json_ids(episode_ids)?;
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for mode in modes {
            sql::query(
                r#"INSERT INTO "FerrofinIntroSkipperSeasonStates"
                   ("SeasonId", "Type", "SettledReanalysisEpisodeIds") VALUES (?1, ?2, ?3)
                   ON CONFLICT ("SeasonId", "Type") DO UPDATE SET
                       "SettledReanalysisEpisodeIds" = excluded."SettledReanalysisEpisodeIds""#,
            )
            .bind(season_id.to_string())
            .bind(mode.value())
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn reset_items(
        &self,
        item_ids: &[Uuid],
        modes: &[AnalysisMode],
        (preserve_subtitle_modes, preserve_automatic_modes): (&[AnalysisMode], &[AnalysisMode]),
    ) -> Result<(), ServiceError> {
        if item_ids.is_empty() || modes.is_empty() {
            return Ok(());
        }
        let values = |modes: &[AnalysisMode]| {
            serde_json::to_string(&modes.iter().map(|m| m.value()).collect::<Vec<_>>())
                .map_err(|e| ServiceError::backend(e.to_string()))
        };
        let modes = values(modes)?;
        let ids = json_ids(item_ids)?;
        // One transaction, so the episodes are re-analysed rather than left
        // marked analysed without their segments. An automatic row beside a
        // user's of its mode is never analysed again, so it stays.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let reset: Vec<(String,)> = sql::query_as(
            r#"DELETE FROM "FerrofinIntroSkipperSegments" AS s
               WHERE "ItemId" IN (SELECT value FROM json_each(?1))
                 AND "Type" IN (SELECT CAST(value AS BIGINT) FROM json_each(?2))
                 AND "IsUserProvided" = 0
                 AND NOT ("Source" = ?4
                          AND "Type" IN (SELECT CAST(value AS BIGINT) FROM json_each(?3)))
                 AND "Type" NOT IN (SELECT CAST(value AS BIGINT) FROM json_each(?5))
                 AND NOT EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSegments" AS u
                                 WHERE u."ItemId" = s."ItemId" AND u."Type" = s."Type"
                                   AND u."IsUserProvided" = 1)
               RETURNING "ItemId""#,
        )
        .bind(&ids)
        .bind(&modes)
        .bind(values(preserve_subtitle_modes)?)
        .bind(SegmentSource::Subtitle.value())
        .bind(values(preserve_automatic_modes)?)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let reset: Vec<&str> = reset.iter().map(|(id,)| id.as_str()).collect();
        enqueue(
            &mut tx,
            &serde_json::to_string(&reset).map_err(|e| ServiceError::backend(e.to_string()))?,
        )
        .await?;
        // Without their records the items are analysed again, rather than
        // left as having no segments.
        sql::query(
            r#"DELETE FROM "FerrofinIntroSkipperAnalyzedItems"
               WHERE "ItemId" IN (SELECT value FROM json_each(?1))
                 AND "Type" IN (SELECT CAST(value AS BIGINT) FROM json_each(?2))"#,
        )
        .bind(&ids)
        .bind(&modes)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn forget_items(
        &self,
        item_ids: &[Uuid],
        erase_tombstones: bool,
        journal_every_item: bool,
    ) -> Result<u64, ServiceError> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let ids = json_ids(item_ids)?;
        // One transaction, as `reset_items`: never left analysed without
        // its segments.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // A user's erase journals every addressed item, rows deleted or not,
        // as 12.0 does: only a publish heals stale published rows. A changed
        // file's prune journals the items holding a segment, deleted or kept
        // (a kept user segment is published back): its scan clears the
        // item's published rows itself, so an item without one is done.
        let held: Option<String> = if journal_every_item {
            Some(ids.clone())
        } else {
            sql::query_scalar(
                r#"SELECT json_group_array(DISTINCT "ItemId") FROM "FerrofinIntroSkipperSegments"
                   WHERE "ItemId" IN (SELECT value FROM json_each(?1))"#,
            )
            .bind(&ids)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?
        };
        let mut removed = sql::query(
            r#"DELETE FROM "FerrofinIntroSkipperSegments"
               WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND "IsUserProvided" = 0"#,
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if erase_tombstones {
            removed += sql::query(
                r#"DELETE FROM "FerrofinIntroSkipperTombstones"
                   WHERE "ItemId" IN (SELECT value FROM json_each(?1))"#,
            )
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        }
        clear_records(&mut tx, &ids, None).await?;
        enqueue(&mut tx, held.as_deref().unwrap_or("[]")).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(removed)
    }
}

/// The two spellings an Intro Skipper id column may hold: the store's own
/// lowercase hyphenated form ([`Uuid::to_string`]), and the uppercase one
/// `BaseItems` uses ([`ferrofin_db::store::guid_to_db`]). Matching both keeps the
/// `(ItemId, Type)` / `(SeasonId, …)` indexes usable where `lower()` would not.
fn spellings(id: Uuid) -> (String, String) {
    (id.to_string(), ferrofin_db::store::guid_to_db(id))
}

/// The Intro Skipper's half of a re-key
/// ([`crate::item_persistence_service::rekey_rows`]'s move of `from` to the
/// unstored id `to`), inside the caller's transaction: every row naming
/// `from` — its segments, tombstones and analysis records (`ItemId`), its exclusion and, as
/// a season (or a movie, its own season), its excluded episodes (`EpisodeId`/`SeasonId`),
/// its season state and overrides (`SeasonId`) and its membership in every season's
/// settled list (`SettledReanalysisEpisodeIds`, element-wise) — names `to` instead, in the
/// store's lowercase form. Rows already keyed
/// by `to` belong to an item an older scan pruned (the plugin keeps a removed
/// item's rows), and give way to the moving item's, as the media segments
/// and trickplay rows of an unstored id do.
///
/// # Errors
/// A database failure (the caller's savepoint undoes the move).
pub(crate) async fn move_item_rows(
    conn: &mut sql::Conn<'_>,
    from: Uuid,
    to: Uuid,
    listed: bool,
) -> Result<(), sqlx::Error> {
    let (to_lower, to_upper) = spellings(to);
    for sql in [
        r#"DELETE FROM "FerrofinIntroSkipperSegments" WHERE "ItemId" IN (?1, ?2)"#,
        r#"DELETE FROM "FerrofinIntroSkipperTombstones" WHERE "ItemId" IN (?1, ?2)"#,
        r#"DELETE FROM "FerrofinIntroSkipperAnalyzedItems" WHERE "ItemId" IN (?1, ?2)"#,
        r#"DELETE FROM "FerrofinIntroSkipperDisabledEpisodes"
           WHERE "EpisodeId" IN (?1, ?2) OR "SeasonId" IN (?1, ?2)"#,
        r#"DELETE FROM "FerrofinIntroSkipperSeasonStates" WHERE "SeasonId" IN (?1, ?2)"#,
        r#"DELETE FROM "FerrofinIntroSkipperSeasonOverrides" WHERE "SeasonId" IN (?1, ?2)"#,
    ] {
        sql::query(sql)
            .bind(&to_lower)
            .bind(&to_upper)
            .execute(&mut *conn)
            .await?;
    }
    carry_rows(conn, from, to, listed).await
}

/// Whether an item stored as `type_name` can be named in a season's
/// settled list: the plugin queues Episodes and Movies (a `Video` a scan
/// moves to either kind was one of them). A season — the boot repair's
/// moves, [`crate::adoption_repairs::rekey_virtual_seasons`] — never is, so
/// its move reads no list.
pub(crate) fn listable_type(type_name: &str) -> bool {
    matches!(
        type_name.rsplit('.').next(),
        Some("Episode" | "Movie" | "Video")
    )
}

/// The Intro Skipper's half of a fold
/// ([`crate::item_persistence_service::rekey_rows`] merging the stored row
/// `loser` into the stored row `kept`; both stand for one item), inside the
/// caller's transaction. Per (item, mode) the kept row's own data wins,
/// except that a segment the user set beats an analysed one
/// (`IsUserProvided`, the rule the plugin's `UpdateTimestampAsync` applies to
/// one item): `kept`'s analysed segments of a mode give way to `loser`'s
/// user-set ones when `kept` has none set by the user, and `loser`'s segments
/// and analysis record of a mode `kept` still holds go. An exclusion is kept from either row (the
/// user excluded that file). As a season, `kept`'s state per mode wins, but
/// an analyzer action the user chose on `loser` replaces `kept`'s `Default`;
/// `kept`'s overrides, when it has a row, win whole.
/// Whatever is left of `loser`'s then names `kept`, as a move would, and
/// every settled list naming `loser` names `kept`.
///
/// # Errors
/// A database failure (the caller's savepoint undoes the fold).
pub(crate) async fn fold_item_rows(
    conn: &mut sql::Conn<'_>,
    loser: Uuid,
    kept: Uuid,
    listed: bool,
) -> Result<(), sqlx::Error> {
    let (loser_lower, loser_upper) = spellings(loser);
    let (kept_lower, kept_upper) = spellings(kept);
    for sql in [
        // The kept row's analysed segments of a mode the loser's user set…
        r#"DELETE FROM "FerrofinIntroSkipperSegments" AS k
           WHERE k."ItemId" IN (?3, ?4) AND k."IsUserProvided" = 0
             AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSegments" AS l
                         WHERE l."ItemId" IN (?1, ?2) AND l."Type" = k."Type"
                           AND l."IsUserProvided" <> 0)
             AND NOT EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSegments" AS u
                             WHERE u."ItemId" IN (?3, ?4) AND u."Type" = k."Type"
                               AND u."IsUserProvided" <> 0)"#,
        // …then the loser's of every mode the kept row still holds.
        r#"DELETE FROM "FerrofinIntroSkipperSegments" AS l
           WHERE l."ItemId" IN (?1, ?2)
             AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSegments" AS k
                         WHERE k."ItemId" IN (?3, ?4) AND k."Type" = l."Type")"#,
        // So do its analysis records, by mode.
        r#"DELETE FROM "FerrofinIntroSkipperAnalyzedItems" AS l
           WHERE l."ItemId" IN (?1, ?2)
             AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperAnalyzedItems" AS k
                         WHERE k."ItemId" IN (?3, ?4) AND k."Type" = l."Type")"#,
        // A season's chosen analyzer action fills the kept season's default, the
        // lowercase row's where both spellings hold one.
        r#"UPDATE "FerrofinIntroSkipperSeasonStates" AS k
           SET "Action" = (SELECT l."Action" FROM "FerrofinIntroSkipperSeasonStates" AS l
                           WHERE l."SeasonId" IN (?1, ?2) AND l."Type" = k."Type"
                             AND l."Action" <> 0 ORDER BY l."SeasonId" DESC LIMIT 1)
           WHERE k."SeasonId" IN (?3, ?4) AND k."Action" = 0
             AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSeasonStates" AS l
                         WHERE l."SeasonId" IN (?1, ?2) AND l."Type" = k."Type"
                           AND l."Action" <> 0)"#,
        // The kept season's state of a mode wins over the loser's.
        r#"DELETE FROM "FerrofinIntroSkipperSeasonStates" AS l
           WHERE l."SeasonId" IN (?1, ?2)
             AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSeasonStates" AS k
                         WHERE k."SeasonId" IN (?3, ?4) AND k."Type" = l."Type")"#,
        // So do its overrides, whole.
        r#"DELETE FROM "FerrofinIntroSkipperSeasonOverrides"
           WHERE "SeasonId" IN (?1, ?2)
             AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSeasonOverrides"
                         WHERE "SeasonId" IN (?3, ?4))"#,
    ] {
        sql::query(sql)
            .bind(&loser_lower)
            .bind(&loser_upper)
            .bind(&kept_lower)
            .bind(&kept_upper)
            .execute(&mut *conn)
            .await?;
    }
    carry_rows(conn, loser, kept, listed).await
}

/// Renames `from` to `to` (lowercase) in every Intro Skipper id column and,
/// when `from` can be listed ([`listable_type`]), in every settled list.
///
/// `to`'s own upper-case rows take the lowercase form first, then `from`'s
/// lowercase rows move, then its upper-case ones. A rename that would meet a
/// primary key (a record, an exclusion, a mode's state or a season's overrides)
/// leaves the row that is there already, and the renamed one is dropped. So a row
/// of `to` wins over `from`'s, and a lowercase row, the form this store writes,
/// over the same id's upper-case one. Segments and tombstones have no such key:
/// `from`'s all move, and of `to`'s only an upper-case segment of a mode that its
/// lowercase rows hold goes.
async fn carry_rows(
    conn: &mut sql::Conn<'_>,
    from: Uuid,
    to: Uuid,
    listed: bool,
) -> Result<(), sqlx::Error> {
    let (to_lower, to_upper) = spellings(to);
    let (from_lower, from_upper) = spellings(from);
    // An id with no letter has one spelling, and its rows stay as they are.
    if to_upper != to_lower {
        // The upper-case segments of a mode the lowercase rows hold.
        sql::query(
            r#"DELETE FROM "FerrofinIntroSkipperSegments" AS u
               WHERE u."ItemId" = ?2
                 AND EXISTS (SELECT 1 FROM "FerrofinIntroSkipperSegments" AS l
                             WHERE l."ItemId" = ?1 AND l."Type" = u."Type")"#,
        )
        .bind(&to_lower)
        .bind(&to_upper)
        .execute(&mut *conn)
        .await?;
    }
    // The first to take a key keeps it.
    let sources = [&to_upper, &from_lower, &from_upper];
    for source in sources.into_iter().filter(|&source| *source != to_lower) {
        for sql in [
            r#"UPDATE "FerrofinIntroSkipperSegments" SET "ItemId" = ?1 WHERE "ItemId" = ?2"#,
            r#"UPDATE "FerrofinIntroSkipperTombstones" SET "ItemId" = ?1 WHERE "ItemId" = ?2"#,
            r#"UPDATE OR IGNORE "FerrofinIntroSkipperAnalyzedItems" SET "ItemId" = ?1
               WHERE "ItemId" = ?2"#,
            r#"DELETE FROM "FerrofinIntroSkipperAnalyzedItems" WHERE "ItemId" = ?2"#,
            r#"UPDATE OR IGNORE "FerrofinIntroSkipperDisabledEpisodes" SET "EpisodeId" = ?1
               WHERE "EpisodeId" = ?2"#,
            r#"DELETE FROM "FerrofinIntroSkipperDisabledEpisodes" WHERE "EpisodeId" = ?2"#,
            r#"UPDATE OR IGNORE "FerrofinIntroSkipperDisabledEpisodes" SET "SeasonId" = ?1
               WHERE "SeasonId" = ?2"#,
            r#"DELETE FROM "FerrofinIntroSkipperDisabledEpisodes" WHERE "SeasonId" = ?2"#,
            r#"UPDATE OR IGNORE "FerrofinIntroSkipperSeasonStates" SET "SeasonId" = ?1
               WHERE "SeasonId" = ?2"#,
            r#"DELETE FROM "FerrofinIntroSkipperSeasonStates" WHERE "SeasonId" = ?2"#,
            r#"UPDATE OR IGNORE "FerrofinIntroSkipperSeasonOverrides" SET "SeasonId" = ?1
               WHERE "SeasonId" = ?2"#,
            r#"DELETE FROM "FerrofinIntroSkipperSeasonOverrides" WHERE "SeasonId" = ?2"#,
        ] {
            sql::query(sql)
                .bind(&to_lower)
                .bind(source)
                .execute(&mut *conn)
                .await?;
        }
    }
    for sql in [
        // Publishing still owed moves with the rows: a marker becomes the
        // target's (raised, due now), and so do the journaled deletes.
        r#"INSERT INTO "FerrofinIntroSkipperProjectionQueue" ("ItemId", "Version")
           SELECT ?3, 1 FROM "FerrofinIntroSkipperProjectionQueue" WHERE "ItemId" IN (?1, ?2) LIMIT 1
           ON CONFLICT ("ItemId") DO UPDATE SET "Version" = "Version" + 1, "NextAttemptAt" = NULL"#,
        r#"DELETE FROM "FerrofinIntroSkipperProjectionQueue" WHERE "ItemId" IN (?1, ?2)"#,
        r#"UPDATE "FerrofinIntroSkipperProjectionOperations" SET "ItemId" = ?3
           WHERE "ItemId" IN (?1, ?2)"#,
    ] {
        sql::query(sql)
            .bind(&from_lower)
            .bind(&from_upper)
            .bind(&to_lower)
            .execute(&mut *conn)
            .await?;
    }
    if !listed {
        return Ok(());
    }
    // The settled lists, element-wise (either spelling), in their order,
    // without a duplicate where the list already named `to`. `instr` finds
    // the rows to touch without parsing every list; one that is not JSON is
    // left as it is (it reads as empty, `id_set`).
    let renamed = |column: &str| {
        format!(
            r#""{column}" = CASE WHEN json_valid("{column}") THEN (
                   SELECT json_group_array(v) FROM (
                       SELECT CASE WHEN lower(e.value) = ?1 THEN ?2 ELSE e.value END AS v,
                              min(e.key) AS k
                       FROM json_each("{column}") AS e
                       GROUP BY v ORDER BY k))
               ELSE "{column}" END"#
        )
    };
    let sql = format!(
        r#"UPDATE "FerrofinIntroSkipperSeasonStates" SET {}
           WHERE instr(lower("SettledReanalysisEpisodeIds"), ?1) > 0"#,
        renamed("SettledReanalysisEpisodeIds"),
    );
    sql::query(sql::AssertSqlSafe(sql))
        .bind(&from_lower)
        .bind(&to_lower)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_db;

    #[tokio::test]
    async fn actions_persist_per_season_and_mode() {
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let season = Uuid::from_u128(7);
        let other = Uuid::from_u128(8);
        assert!(store.analyzer_actions(season).await.unwrap().is_empty());
        store
            .set_analyzer_actions(
                season,
                &[
                    (AnalysisMode::Introduction, AnalyzerAction::None),
                    (AnalysisMode::Credits, AnalyzerAction::BlackFrame),
                ],
            )
            .await
            .unwrap();
        // Replaces only the named mode.
        store
            .set_analyzer_actions(
                season,
                &[(AnalysisMode::Credits, AnalyzerAction::Chromaprint)],
            )
            .await
            .unwrap();
        let actions = store.analyzer_actions(season).await.unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[&AnalysisMode::Introduction], AnalyzerAction::None);
        assert_eq!(actions[&AnalysisMode::Credits], AnalyzerAction::Chromaprint);
        assert!(store.analyzer_actions(other).await.unwrap().is_empty());

        store
            .set_analyzer_actions(other, &[(AnalysisMode::Recap, AnalyzerAction::Chapter)])
            .await
            .unwrap();
        store.retain_seasons(&[other]).await.unwrap();
        assert!(store.analyzer_actions(season).await.unwrap().is_empty());
        assert_eq!(store.analyzer_actions(other).await.unwrap().len(), 1);
    }

    fn seg(item: u128, mode: AnalysisMode, start: f64, end: f64, user: bool) -> StoredSegment {
        StoredSegment {
            item_id: Uuid::from_u128(item),
            mode,
            start,
            end,
            is_user_provided: user,
            source: if user {
                SegmentSource::User
            } else {
                SegmentSource::Chromaprint
            },
            config_hash: if user { String::new() } else { "h1".to_owned() },
        }
    }

    /// 12.0's `ReplaceAutoSegmentsAsync` on the database: an analysed find
    /// is refused only where it overlaps the user's intro (B17) or, as
    /// credits, an intro; a write keeps several segments of a mode, and an
    /// equal range (within the epsilon) is kept, not stored twice.
    #[tokio::test]
    async fn analysis_writes_follow_replace_auto_segments() {
        use AnalysisMode::{Commercial, Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(1);
        assert!(
            store
                .update_timestamp(seg(1, Introduction, 0.0, 30.0, true))
                .await
                .unwrap()
        );
        for (mode, start, end, stored) in [
            (Introduction, 5.0, 35.0, false),
            (Introduction, 300.0, 330.0, true),
            (Credits, 20.0, 60.0, false),
            (Credits, 1300.0, 1400.0, true),
            (Credits, 1310.0, 1400.0, true),
        ] {
            let found = seg(1, mode, start, end, false);
            assert_eq!(
                store.update_timestamp(found).await.unwrap(),
                stored,
                "{mode:?} {start}"
            );
        }
        let ads = |end| {
            [
                seg(1, Commercial, 600.0, end, false),
                seg(1, Commercial, 900.0, 930.0, false),
            ]
        };
        let chapter = Some(SegmentSource::Chapter);
        let first = store
            .replace_automatic(item, Commercial, &ads(630.0), chapter, "h1")
            .await
            .unwrap();
        assert_eq!((first.written, first.changed), (2, true));
        let again = store
            .replace_automatic(item, Commercial, &ads(630.0005), chapter, "h1")
            .await
            .unwrap();
        assert_eq!((again.written, again.changed), (2, false));
        let mut rows = store.segments(item).await.unwrap();
        rows.sort_by(|a, b| a.start.total_cmp(&b.start));
        let shape: Vec<_> = rows
            .iter()
            .map(|s| (s.mode, s.start, s.is_user_provided))
            .collect();
        assert_eq!(
            shape,
            [
                (Introduction, 0.0, true),
                (Introduction, 300.0, false),
                (Commercial, 600.0, false),
                (Commercial, 900.0, false),
                (Credits, 1310.0, false),
            ]
        );
        assert_eq!(rows[2].source, SegmentSource::Chapter);
        assert_eq!(rows[4].config_hash, "h1");

        // Excluding the episode hides its automatic segments from output,
        // not from the store; what a user entered is still served.
        let season = Uuid::from_u128(9);
        store.set_excluded(season, item, true).await.unwrap();
        assert_eq!(
            store.excluded_episodes(season).await.unwrap(),
            HashSet::from([item])
        );
        assert_eq!(
            store.segments_unless_excluded(item).await.unwrap(),
            [seg(1, Introduction, 0.0, 30.0, true)]
        );
        store.retain_seasons(&[]).await.unwrap();
        assert_eq!(store.segments_unless_excluded(item).await.unwrap().len(), 5);

        // Deletes: one Commercial by range, a whole mode, whole items.
        assert_eq!(
            store
                .delete_timestamp(item, Commercial, None)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .delete_timestamp(item, Commercial, Some((900.0, 930.0)))
                .await
                .unwrap(),
            1
        );
        let kept = store.delete_mode(Credits, true).await.unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        // A mode erase keeps a user's segment and names its item.
        assert_eq!(store.delete_mode(Introduction, true).await.unwrap(), [item]);
        assert_eq!(store.stored_item_ids().await.unwrap(), [item]);
        // Two segments and the deleted Commercial's tombstone.
        assert_eq!(store.delete_items(&[item]).await.unwrap(), 3);
        let segments = store.segments(item).await.unwrap();
        assert!(segments.is_empty(), "{segments:?}");
    }

    /// The records of `items`, by item and mode: (hash, file version, keep
    /// hash).
    async fn records_of(
        store: &dyn IntroSkipperStore,
        items: &[Uuid],
    ) -> HashMap<(Uuid, AnalysisMode), (String, Option<i64>, Option<String>)> {
        store
            .analysis_records(items)
            .await
            .unwrap()
            .into_iter()
            .map(|(key, r)| (key, (r.config_hash, r.file_version, r.keep_hash)))
            .collect()
    }

    /// PR 1197's facade (`ConfirmKeepHashesAsync`,
    /// `RequestAnalysisRecheckAsync`): a record's keep hash is written with
    /// it, confirmed only while it holds the hash verification judged, and a
    /// re-check request replaces the token and gives every record without one
    /// (a restore's re-arm) an empty keep hash, which matches none.
    #[tokio::test]
    async fn keep_hashes_and_the_recheck_request() {
        use AnalysisMode::{Credits, Introduction, Recap};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        assert_eq!(store.analysis_recheck_request().await.unwrap(), "");
        store
            .mark_analyzed(Introduction, &[(a, None)], "H1", "K1")
            .await
            .unwrap();
        store
            .mark_analyzed(Credits, &[(b, None)], "H2", "K2")
            .await
            .unwrap();
        store.rearm_analysis(c, Recap, "H3").await.unwrap();
        // A record a pass wrote since wins over a re-arm.
        store.rearm_analysis(a, Introduction, "H9").await.unwrap();
        let keep = |records: &HashMap<_, (String, Option<i64>, Option<String>)>, id, mode| {
            records[&(id, mode)].2.clone()
        };
        let records = records_of(&store, &[a, b, c]).await;
        assert_eq!(records[&(a, Introduction)].0, "H1");
        assert_eq!(keep(&records, a, Introduction).as_deref(), Some("K1"));
        assert_eq!(records[&(c, Recap)], ("H3".to_owned(), None, None));

        let confirm = |mode, hash: &str, item| KeepConfirmation {
            mode,
            config_hash: hash.to_owned(),
            keep_hash: "K3".to_owned(),
            item_ids: vec![item],
        };
        store
            .confirm_keep_hashes(&[
                confirm(Introduction, "H1", a),
                // Rewritten since it was judged: left as it is.
                confirm(Credits, "OLD", b),
            ])
            .await
            .unwrap();
        let records = records_of(&store, &[a, b, c]).await;
        assert_eq!(keep(&records, a, Introduction).as_deref(), Some("K3"));
        assert_eq!(keep(&records, b, Credits).as_deref(), Some("K2"));

        store.request_analysis_recheck().await.unwrap();
        let first = store.analysis_recheck_request().await.unwrap();
        assert_eq!(first.len(), 32, "{first}");
        let records = records_of(&store, &[a, b, c]).await;
        assert_eq!(keep(&records, a, Introduction).as_deref(), Some("K3"));
        assert_eq!(keep(&records, c, Recap).as_deref(), Some(""));
        store.request_analysis_recheck().await.unwrap();
        assert_ne!(store.analysis_recheck_request().await.unwrap(), first);
    }

    /// The file version each record is written with (12.0's
    /// `RecordedFileVersion`, `MarkItemsAnalyzedAsync`) replaces the earlier
    /// one, unknown ones included; `BackfillFileVersionsAsync` stamps only a
    /// record without one, of every mode of the item.
    #[tokio::test]
    async fn file_versions_are_recorded_per_record() {
        use AnalysisMode::{Preview, Recap};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let version = |records: &HashMap<_, (String, Option<i64>, Option<String>)>, id, mode| {
            records[&(id, mode)].1
        };
        store
            .mark_analyzed(Recap, &[(a, Some(-7)), (b, Some(i64::MAX))], "H", "K")
            .await
            .unwrap();
        store
            .mark_analyzed(Preview, &[(a, None)], "H", "K")
            .await
            .unwrap();
        store
            .backfill_file_versions(&HashMap::from([(a, 5), (b, 6)]))
            .await
            .unwrap();
        let records = records_of(&store, &[a, b]).await;
        assert_eq!(version(&records, a, Recap), Some(-7));
        assert_eq!(version(&records, b, Recap), Some(i64::MAX));
        assert_eq!(version(&records, a, Preview), Some(5));
        store
            .mark_analyzed(Recap, &[(a, None), (b, Some(8))], "H2", "K")
            .await
            .unwrap();
        let records = records_of(&store, &[a, b]).await;
        assert_eq!(
            records[&(a, Recap)],
            ("H2".to_owned(), None, Some("K".to_owned()))
        );
        assert_eq!(version(&records, b, Recap), Some(8));
        // An item named twice has its last version.
        store
            .mark_analyzed(
                Recap,
                &[(a, Some(1)), (b, Some(3)), (b, None), (a, Some(2))],
                "H",
                "K",
            )
            .await
            .unwrap();
        let records = records_of(&store, &[a, b]).await;
        assert_eq!(version(&records, a, Recap), Some(2));
        assert_eq!(version(&records, b, Recap), None);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one item's records through every write
    async fn records_follow_each_analysed_item() {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let season = Uuid::from_u128(9);
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        store
            .set_analyzer_actions(season, &[(Credits, AnalyzerAction::BlackFrame)])
            .await
            .unwrap();
        let unversioned = |ids: &[Uuid]| -> Vec<(Uuid, Option<i64>)> {
            ids.iter().map(|id| (*id, None)).collect()
        };
        store
            .mark_analyzed(Introduction, &unversioned(&[a, b, c]), "H1", "K")
            .await
            .unwrap();
        store
            .mark_analyzed(Credits, &unversioned(&[a, b]), "H2", "K")
            .await
            .unwrap();
        let recorded = |mode| {
            let store = store.clone();
            async move {
                let mut ids: Vec<Uuid> = records_of(&store, &[a, b, c])
                    .await
                    .into_keys()
                    .filter(|(_, of)| *of == mode)
                    .map(|(id, _)| id)
                    .collect();
                ids.sort_unstable();
                ids
            }
        };
        assert_eq!(recorded(Introduction).await, [a, b, c]);
        assert_eq!(records_of(&store, &[a]).await[&(a, Introduction)].0, "H1");
        let states = store.season_states(season).await.unwrap();
        assert_eq!(
            states[&Credits].action,
            AnalyzerAction::BlackFrame,
            "the action is kept"
        );
        // One item's record of one mode, then of every mode.
        store
            .clear_analysis(Some(Introduction), &[c])
            .await
            .unwrap();
        store.clear_analysis(None, &[a]).await.unwrap();
        assert_eq!(recorded(Introduction).await, [b]);
        assert_eq!(recorded(Credits).await, [b]);
        store
            .record_settled(season, &[Introduction], &[a, b])
            .await
            .unwrap();
        assert_eq!(
            store.season_states(season).await.unwrap()[&Introduction].settled_episode_ids,
            HashSet::from([a, b])
        );

        // A stale automatic segment goes, a user's and a current one stay.
        store
            .update_timestamp(seg(1, Introduction, 0.0, 30.0, false))
            .await
            .unwrap();
        store
            .update_timestamp(seg(2, Introduction, 0.0, 30.0, true))
            .await
            .unwrap();
        store
            .update_timestamp(seg(3, Credits, 900.0, 960.0, false))
            .await
            .unwrap();
        assert_eq!(
            store
                .clean_stale_automatic(&[a, b], Introduction, "H9")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .clean_stale_automatic(&[c], Credits, "h1")
                .await
                .unwrap(),
            0
        );
        // A reset deletes the automatic segments of its modes and their
        // records, together; a kept mode's segments stay.
        store
            .mark_analyzed(Credits, &unversioned(&[c]), "h1", "K")
            .await
            .unwrap();
        store
            .reset_items(&[c], &[Credits], (&[], &[Credits]))
            .await
            .unwrap();
        assert_eq!(store.segments(c).await.unwrap().len(), 1, "kept");
        assert_eq!(recorded(Credits).await, [b]);
        store
            .reset_items(&[b, c], &[Credits], (&[], &[]))
            .await
            .unwrap();
        let segments = store.segments(c).await.unwrap();
        assert!(segments.is_empty(), "{segments:?}");
        assert_eq!(
            store.segments(b).await.unwrap().len(),
            1,
            "user-provided stays"
        );
        assert_eq!(recorded(Credits).await, Vec::<Uuid>::new());
    }

    /// `TestSeasonReanalysis.ResetItemsForReanalysisAsync_DeletesAutomaticSegmentsOfResetModes_PreservesUserRowsAndOtherModes`
    /// (12.0 at `e29a760`): the reset deletes the automatic segments of its
    /// modes and drops their records; a user's segment, a tombstone, another
    /// mode's segment, a subtitle segment of a mode it preserves, and an
    /// automatic segment beside a user's of its mode (nothing would analyse
    /// it again) stay. The season's action and the other mode's record stay.
    #[allow(clippy::too_many_lines)] // the upstream case, row by row
    async fn reset_rules(store: &dyn IntroSkipperStore) {
        use AnalysisMode::{Credits, Introduction, Preview, Recap};
        let season = Uuid::from_u128(0x50);
        let (auto, user, mixed, user_preview) = (
            Uuid::from_u128(0x51),
            Uuid::from_u128(0x52),
            Uuid::from_u128(0x53),
            Uuid::from_u128(0x54),
        );
        let row = |item: Uuid, mode, (start, end), source| StoredSegment {
            item_id: item,
            mode,
            start,
            end,
            is_user_provided: source == SegmentSource::User,
            source,
            config_hash: if source == SegmentSource::User {
                String::new()
            } else {
                "hash".to_owned()
            },
        };
        let rows = [
            // Automatic intro: deleted.
            row(auto, Introduction, (0.0, 30.0), SegmentSource::Chapter),
            // Both an automatic and a user's intro: the episode is the
            // user's for the mode, so its automatic row stays.
            row(mixed, Introduction, (0.0, 60.0), SegmentSource::Chromaprint),
            row(mixed, Introduction, (300.0, 330.0), SegmentSource::User),
            // A deleted automatic intro (a tombstone): stays.
            row(auto, Introduction, (60.0, 90.0), SegmentSource::Chapter),
            // A user's intro: stays.
            row(user, Introduction, (0.0, 30.0), SegmentSource::User),
            // A mode outside the reset: stays.
            row(auto, Recap, (40.0, 60.0), SegmentSource::Chapter),
            // Credits and their derived preview go; a subtitle preview
            // stays until its analyzer finishes, and a user's preview stays.
            // A subtitle row of a mode the reset does not preserve goes.
            row(auto, Credits, (1000.0, 1100.0), SegmentSource::Chapter),
            row(auto, Credits, (900.0, 950.0), SegmentSource::Subtitle),
            row(
                auto,
                Preview,
                (1100.0, 1320.0),
                SegmentSource::CreditsDerived,
            ),
            row(auto, Preview, (1060.0, 1090.0), SegmentSource::Subtitle),
            row(user_preview, Preview, (1100.0, 1320.0), SegmentSource::User),
        ];
        for segment in rows {
            store
                .change_segments(segment.item_id, &|_: &ItemRows| SegmentChange {
                    insert: vec![segment.clone()],
                    ..SegmentChange::default()
                })
                .await
                .unwrap();
        }
        store
            .delete_timestamp(auto, Introduction, Some((60.0, 90.0)))
            .await
            .unwrap();
        store
            .set_analyzer_actions(
                season,
                &[
                    (Introduction, AnalyzerAction::Chromaprint),
                    (Recap, AnalyzerAction::Default),
                ],
            )
            .await
            .unwrap();
        for (mode, ids, hash) in [
            (Introduction, &[auto, user, mixed][..], "hash"),
            (Recap, &[auto][..], "recap-hash"),
            (Credits, &[auto, user_preview][..], "credits-hash"),
            (Preview, &[auto, user_preview][..], "preview-hash"),
        ] {
            let items: Vec<(Uuid, Option<i64>)> = ids.iter().map(|id| (*id, None)).collect();
            store.mark_analyzed(mode, &items, hash, "K").await.unwrap();
        }

        store
            .reset_items(
                &[auto, user, mixed, user_preview],
                &[Introduction, Credits, Preview],
                (&[Preview], &[]),
            )
            .await
            .unwrap();

        let of = |segments: Vec<StoredSegment>, mode| -> Vec<(f64, SegmentSource)> {
            let mut kept: Vec<(f64, SegmentSource)> = segments
                .into_iter()
                .filter(|s| s.mode == mode)
                .map(|s| (s.start, s.source))
                .collect();
            kept.sort_by(|a, b| a.0.total_cmp(&b.0));
            kept
        };
        let rows = store.item_rows(auto).await.unwrap();
        assert_eq!(of(rows.segments.clone(), Introduction), []);
        assert_eq!(of(rows.tombstones, Introduction).len(), 1);
        assert_eq!(
            of(rows.segments.clone(), Recap),
            [(40.0, SegmentSource::Chapter)]
        );
        assert_eq!(of(rows.segments.clone(), Credits), []);
        assert_eq!(
            of(rows.segments, Preview),
            [(1060.0, SegmentSource::Subtitle)]
        );
        assert_eq!(
            of(store.segments(user).await.unwrap(), Introduction),
            [(0.0, SegmentSource::User)]
        );
        assert_eq!(
            of(store.segments(mixed).await.unwrap(), Introduction),
            [
                (0.0, SegmentSource::Chromaprint),
                (300.0, SegmentSource::User)
            ]
        );
        assert_eq!(
            of(store.segments(user_preview).await.unwrap(), Preview),
            [(1100.0, SegmentSource::User)]
        );

        // The reset modes' records are gone; the season's action and the
        // other mode's record stay.
        let records = records_of(store, &[auto, user, mixed, user_preview]).await;
        assert_eq!(
            records.into_iter().collect::<Vec<_>>(),
            [(
                (auto, Recap),
                ("recap-hash".to_owned(), None, Some("K".to_owned()))
            )]
        );
        let states = store.season_states(season).await.unwrap();
        assert_eq!(states[&Introduction].action, AnalyzerAction::Chromaprint);
    }

    /// `TestSeasonReanalysis.SeasonStateAndAnalysisRecords_UpsertWithoutClobberingEachOther`
    /// (12.0 at `e29a760`): the records, the action and the settled
    /// reanalysis set are written apart; a reset drops only its items'
    /// records, so an episode it did not name keeps its own.
    async fn reset_keeps_other_records(store: &dyn IntroSkipperStore) {
        use AnalysisMode::Introduction;
        let season = Uuid::from_u128(0x60);
        let (a, b) = (Uuid::from_u128(0x61), Uuid::from_u128(0x62));
        let completed = [
            a,
            b,
            Uuid::from_u128(0x63),
            Uuid::from_u128(0x64),
            Uuid::from_u128(0x65),
            Uuid::from_u128(0x66),
        ];
        let lower = [
            a,
            b,
            Uuid::from_u128(0x67),
            Uuid::from_u128(0x68),
            Uuid::from_u128(0x69),
        ];
        store
            .mark_analyzed(Introduction, &[(a, None), (b, None)], "hash-a", "K")
            .await
            .unwrap();
        store
            .set_analyzer_actions(season, &[(Introduction, AnalyzerAction::Chromaprint)])
            .await
            .unwrap();
        store
            .record_settled(season, &[Introduction], &completed)
            .await
            .unwrap();
        store
            .record_settled(season, &[Introduction], &lower)
            .await
            .unwrap();
        store
            .reset_items(&[a, Uuid::from_u128(0x6f)], &[Introduction], (&[], &[]))
            .await
            .unwrap();

        let states = store.season_states(season).await.unwrap();
        assert_eq!(states.len(), 1);
        let state = &states[&Introduction];
        assert_eq!(state.action, AnalyzerAction::Chromaprint);
        assert_eq!(state.settled_episode_ids, HashSet::from(lower));
        let records = records_of(store, &[a, b]).await;
        assert_eq!(
            records
                .into_iter()
                .map(|((id, _), r)| (id, r.0))
                .collect::<Vec<_>>(),
            [(b, "hash-a".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_settled_reset_keeps_what_12_0_keeps() {
        let sqlite = FerrofinIntroSkipperStore::new(test_db().await);
        let memory = ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default();
        for store in [&sqlite as &dyn IntroSkipperStore, &memory] {
            reset_rules(store).await;
            reset_keeps_other_records(store).await;
        }
    }

    /// `UpgradeAnalysisHashAsync`, for the chapter source check: only the
    /// named items' records of the mode still under the previous hash move,
    /// with their automatic segments of the mode under it; an item whose
    /// record is missing or under another hash keeps its segments as they are.
    #[tokio::test]
    async fn a_restamp_moves_only_the_previous_hash() {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        for segment in [
            seg(1, Introduction, 0.0, 30.0, false),
            seg(1, Credits, 900.0, 960.0, false),
            seg(2, Introduction, 0.0, 30.0, false),
            seg(3, Introduction, 0.0, 30.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        store
            .mark_analyzed(Introduction, &[(a, None), (b, Some(4))], "h1", "K")
            .await
            .unwrap();
        store
            .upgrade_analysis_hash(Introduction, &[a, c], "h1", "h2")
            .await
            .unwrap();
        let hash = |segments: Vec<StoredSegment>, mode| {
            segments
                .into_iter()
                .find(|s| s.mode == mode)
                .map(|s| s.config_hash)
        };
        assert_eq!(
            hash(store.segments(a).await.unwrap(), Introduction).as_deref(),
            Some("h2")
        );
        assert_eq!(
            hash(store.segments(a).await.unwrap(), Credits).as_deref(),
            Some("h1")
        );
        // Not named, or without a record.
        for id in [b, c] {
            assert_eq!(
                hash(store.segments(id).await.unwrap(), Introduction).as_deref(),
                Some("h1")
            );
        }
        let records = records_of(&store, &[a, b, c]).await;
        assert_eq!(records[&(a, Introduction)].0, "h2");
        assert_eq!(
            records[&(b, Introduction)],
            ("h1".to_owned(), Some(4), Some("K".to_owned()))
        );
        assert_eq!(records.len(), 2);
        // A record under another hash stays as it is.
        store
            .upgrade_analysis_hash(Introduction, &[a], "h1", "h3")
            .await
            .unwrap();
        assert_eq!(records_of(&store, &[a]).await[&(a, Introduction)].0, "h2");
    }

    /// 12.0's disabled items: asked by item whatever season holds the flag
    /// (`GetDisabledItemIdsAsync`), and enabling clears it under every season;
    /// only a write that flips the item's flag reports a change
    /// (`SetItemDisabledCoreAsync`).
    #[tokio::test]
    async fn a_disabled_item_is_read_and_cleared_by_item() {
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (item, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut changed = Vec::new();
        for season in [Uuid::from_u128(8), Uuid::from_u128(9)] {
            changed.push(store.set_excluded(season, item, true).await.unwrap());
        }
        assert_eq!(changed, [true, false]);
        assert_eq!(
            store.disabled_items(&[item, other]).await.unwrap(),
            HashSet::from([item])
        );
        for flipped in [true, false] {
            assert_eq!(
                store
                    .set_excluded(Uuid::from_u128(9), item, false)
                    .await
                    .unwrap(),
                flipped
            );
        }
        let disabled = store.disabled_items(&[item]).await.unwrap();
        assert!(disabled.is_empty(), "{disabled:?}");
        let listed = store.excluded_episodes(Uuid::from_u128(8)).await.unwrap();
        assert!(listed.is_empty(), "{listed:?}");
    }

    /// A mode erase (12.0's `DeleteSegmentsByModeAsync`, PR 1091): the
    /// mode's automatic segments and records go, so the next pass detects it
    /// again; a user's segment, the other modes and their records stay.
    #[tokio::test]
    async fn erasing_a_mode_reopens_it_and_keeps_user_input() {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        for segment in [
            seg(1, Introduction, 0.0, 30.0, false),
            seg(2, Introduction, 5.0, 35.0, true),
            seg(1, Credits, 900.0, 960.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        for mode in [Introduction, Credits] {
            store
                .mark_analyzed(mode, &[(a, None), (b, None)], "h1", "K")
                .await
                .unwrap();
        }

        assert_eq!(store.delete_mode(Introduction, true).await.unwrap(), [b]);

        assert_eq!(
            store.segments(a).await.unwrap(),
            [seg(1, Credits, 900.0, 960.0, false)]
        );
        assert_eq!(
            store.segments(b).await.unwrap(),
            [seg(2, Introduction, 5.0, 35.0, true)]
        );
        let mut left: Vec<(Uuid, AnalysisMode)> =
            records_of(&store, &[a, b]).await.into_keys().collect();
        left.sort_unstable_by_key(|(id, _)| *id);
        assert_eq!(left, [(a, Credits), (b, Credits)]);
    }

    /// A changed file: the item's automatic segments and every record of it
    /// go; its user-provided segment and the other items stay.
    #[tokio::test]
    async fn forgetting_an_item_keeps_user_input_and_the_others() {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        for segment in [
            seg(1, Introduction, 0.0, 30.0, false),
            seg(1, Credits, 900.0, 960.0, true),
            seg(2, Introduction, 0.0, 30.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        for mode in [Introduction, Credits] {
            store
                .mark_analyzed(mode, &[(a, None), (b, None)], "h1", "K")
                .await
                .unwrap();
        }

        assert_eq!(
            store.forget_items(&[a], true, true).await.unwrap(),
            1,
            "rows deleted"
        );

        assert_eq!(
            store.segments(a).await.unwrap(),
            vec![seg(1, Credits, 900.0, 960.0, true)]
        );
        assert_eq!(store.segments(b).await.unwrap().len(), 1);
        let mut left: Vec<(Uuid, AnalysisMode)> =
            records_of(&store, &[a, b]).await.into_keys().collect();
        left.sort_unstable_by_key(|(_, mode)| mode.value());
        assert_eq!(left, [(b, Introduction), (b, Credits)]);
    }

    #[tokio::test]
    async fn segments_of_reads_many_items_at_once() {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        store
            .update_timestamp(seg(1, Introduction, 0.0, 30.0, false))
            .await
            .unwrap();
        store
            .update_timestamp(seg(1, Credits, 900.0, 960.0, false))
            .await
            .unwrap();
        store
            .update_timestamp(seg(2, Introduction, 0.0, 30.0, false))
            .await
            .unwrap();
        let by_item = store
            .segments_of(&[Uuid::from_u128(1), Uuid::from_u128(77)])
            .await
            .unwrap();
        assert_eq!(by_item.len(), 1);
        assert_eq!(by_item[&Uuid::from_u128(1)].len(), 2);
    }

    /// intro-skipper `e1c9d80`: an analyzer's empty write keeps the user's
    /// segments; a segment that is not valid (its end not after its start,
    /// from an older release) is never written, is out of the queue snapshot,
    /// and is cleaned as stale under any hash.
    #[tokio::test]
    async fn automatic_and_invalid_segments_go_alone() {
        use AnalysisMode::{Commercial, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
        store
            .update_timestamp(seg(1, Commercial, 20.0, 30.0, true))
            .await
            .unwrap();
        store
            .update_timestamp(seg(1, Commercial, 0.0, 10.0, false))
            .await
            .unwrap();
        let cleared = store
            .replace_automatic(one, Commercial, &[], Some(SegmentSource::Chapter), "h1")
            .await
            .unwrap();
        assert!(cleared.changed);
        let remaining = store.segments(one).await.unwrap();
        assert_eq!(remaining.len(), 1, "{remaining:?}");
        assert!(remaining[0].is_user_provided);
        assert_eq!((remaining[0].start, remaining[0].end), (20.0, 30.0));

        let invalid = seg(2, Introduction, 30.0, 30.0, false);
        assert!(!store.update_timestamp(invalid.clone()).await.unwrap());
        store
            .change_segments(two, &|_: &ItemRows| SegmentChange {
                insert: vec![invalid.clone()],
                ..SegmentChange::default()
            })
            .await
            .unwrap();
        assert!(store.segments_of(&[two]).await.unwrap().is_empty());
        assert_eq!(
            store
                .clean_stale_automatic(&[two], Introduction, "h1")
                .await
                .unwrap(),
            1
        );
        let left = store.segments(two).await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    /// `CleanStaleAutomaticSegmentsAsync`: a segment a user restored has no
    /// hash, which makes no staleness claim, so an episode analysed again
    /// under another hash (a settings change) keeps it; and an analysed
    /// segment beside a user's of its mode is kept, since analysis never
    /// takes that mode up again. A hashed one under another hash goes.
    #[tokio::test]
    async fn the_stale_cleanup_keeps_a_restored_segment() {
        use AnalysisMode::Introduction;
        use ferrofin_traits::intro_skipper::{SegmentEdit, plan_edit, segment_id};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (restored, beside, stale) =
            (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        for item in [1, 2, 3] {
            store
                .update_timestamp(seg(item, Introduction, 0.0, 30.0, false))
                .await
                .unwrap();
        }
        store
            .delete_timestamp(restored, Introduction, Some((0.0, 30.0)))
            .await
            .unwrap();
        let restore = SegmentEdit::Restore {
            id: segment_id(&seg(1, Introduction, 0.0, 30.0, false)),
        };
        store
            .change_segments(restored, &|rows: &ItemRows| {
                plan_edit(rows, restored, &restore).change
            })
            .await
            .unwrap();
        // The editor adds a user's beside the analysed one.
        let add = SegmentEdit::Add {
            mode: Introduction,
            start: 300.0,
            end: 330.0,
        };
        store
            .change_segments(beside, &|rows: &ItemRows| {
                plan_edit(rows, beside, &add).change
            })
            .await
            .unwrap();
        let cleaned = store
            .clean_stale_automatic(&[restored, beside, stale], Introduction, "h2")
            .await
            .unwrap();
        assert_eq!(cleaned, 1);
        let back = store.segments(restored).await.unwrap();
        assert_eq!(back.len(), 1, "{back:?}");
        assert_eq!((back[0].start, back[0].config_hash.as_str()), (0.0, ""));
        assert_eq!(store.segments(beside).await.unwrap().len(), 2);
        let gone = store.segments(stale).await.unwrap();
        assert!(gone.is_empty(), "{gone:?}");
    }

    /// Every row of the two segment tables, as `(table, start, user)`.
    async fn tier_rows(store: &FerrofinIntroSkipperStore) -> Vec<(String, f64, bool)> {
        sql::query_as(
            r#"SELECT 'segment', "Start", "IsUserProvided" <> 0 FROM "FerrofinIntroSkipperSegments"
               UNION ALL SELECT 'tombstone', "Start", FALSE FROM "FerrofinIntroSkipperTombstones"
               ORDER BY 1, 2, 3"#,
        )
        .fetch_all(store.db.pool())
        .await
        .unwrap()
    }

    /// 12.0's `RebuildDatabaseAsync` keeps only valid segments (a start not
    /// negative, an end after it), tombstones included, and of rows sharing a
    /// range a user's, then a tombstone, then an analysed one.
    #[tokio::test]
    async fn a_rebuild_keeps_valid_rows_by_precedence() {
        use AnalysisMode::{Credits, Introduction, Recap};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(2);
        for segment in [
            seg(2, Introduction, 0.0, 0.0, true),
            seg(2, Credits, 100.0, 130.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        // As an older release stored it: analysis no longer writes one.
        store
            .change_segments(item, &|_: &ItemRows| SegmentChange {
                insert: vec![seg(2, Recap, -1.0, 10.0, false)],
                ..SegmentChange::default()
            })
            .await
            .unwrap();
        store.delete_timestamp(item, Credits, None).await.unwrap();
        // Rows no write path stores side by side: two analysed ones and a
        // user's on the deleted range, and a second copy of the tombstone.
        for sql in [
            r#"INSERT INTO "FerrofinIntroSkipperSegments"
               ("ItemId", "Type", "Start", "End", "IsUserProvided")
               VALUES (?1, 1, 100, 130, 0), (?1, 0, 5, 20, 0), (?1, 0, 5, 20, 0), (?1, 1, 200, 230, 1)"#,
            r#"INSERT INTO "FerrofinIntroSkipperTombstones" ("Id", "ItemId", "Type", "Start", "End")
               VALUES (900, ?1, 1, 100, 130), (901, ?1, 1, 200, 230)"#,
        ] {
            sql::query(sql)
                .bind(item.to_string())
                .execute(store.db.writer())
                .await
                .unwrap();
        }
        assert_eq!(store.rebuild(false).await.unwrap(), Some(6));
        assert_eq!(
            tier_rows(&store).await,
            [
                ("segment".to_owned(), 5.0, false),
                ("segment".to_owned(), 200.0, true),
                ("tombstone".to_owned(), 100.0, false),
            ]
        );
    }

    /// 12.0's `RebuildDatabaseAsync`: a row it cannot read stops it (`409`)
    /// until `forceCleanOnBackupFailure` discards that row. Always on SQLite:
    /// PostgreSQL cannot hold such a row.
    #[tokio::test]
    async fn a_rebuild_stops_at_a_row_it_cannot_read() {
        use AnalysisMode::{Credits, Introduction};
        let store =
            FerrofinIntroSkipperStore::new(ferrofin_db::test_support::sqlite_test_db().await);
        let item = Uuid::from_u128(2);
        for segment in [
            seg(2, Introduction, 5.0, 20.0, true),
            seg(2, Credits, 100.0, 130.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        store.delete_timestamp(item, Credits, None).await.unwrap();
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperTombstones" ("Id", "ItemId", "Type", "Start", "End")
               VALUES (902, ?1, 0, 'damaged', 20)"#,
        )
        .bind(item.to_string())
        .execute(store.db.writer())
        .await
        .unwrap();
        assert_eq!(store.rebuild(false).await.unwrap(), None);
        let tombstones = || async {
            sql::query_scalar::<i64>(r#"SELECT count(*) FROM "FerrofinIntroSkipperTombstones""#)
                .fetch_one(store.db.pool())
                .await
                .unwrap()
        };
        assert_eq!(tombstones().await, 2, "nothing changed");
        assert_eq!(store.rebuild(true).await.unwrap(), Some(1));
        assert_eq!(tier_rows(&store).await.len(), 2);
    }

    /// 12.0's tombstones (`TestSegmentTombstones`): deleting an analysed
    /// segment keeps it as a tombstone with its source, out of every read; a
    /// user's goes for good; an analysis write within the deleted range is
    /// refused, a correction reaching well past it stored.
    #[rstest::rstest]
    #[case::identical_range(10.0, 60.0, false)]
    #[case::shifted_re_detection(12.0, 61.0, false)]
    #[case::a_shorter_piece_of_the_deleted_range(20.0, 50.0, false)]
    #[case::a_correction_reaching_well_past_the_deleted_end(10.0, 120.0, true)]
    #[tokio::test]
    async fn a_deleted_analysed_segment_is_not_stored_again(
        #[case] start: f64,
        #[case] end: f64,
        #[case] stored: bool,
    ) {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(1);
        let blackframe = StoredSegment {
            source: SegmentSource::BlackFrame,
            ..seg(1, Introduction, 10.0, 60.0, false)
        };
        store.update_timestamp(blackframe).await.unwrap();
        store
            .update_timestamp(seg(1, Credits, 1200.0, 1260.0, true))
            .await
            .unwrap();
        assert_eq!(
            store
                .delete_timestamp(item, Introduction, None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store.delete_timestamp(item, Credits, None).await.unwrap(),
            1
        );
        let left = store.segments(item).await.unwrap();
        assert!(left.is_empty(), "{left:?}");
        let tombstone: (i32, String) =
            sql::query_as(r#"SELECT "Source", "ConfigHash" FROM "FerrofinIntroSkipperTombstones""#)
                .fetch_one(store.db.pool())
                .await
                .unwrap();
        assert_eq!(
            tombstone,
            (SegmentSource::BlackFrame.value(), "h1".to_owned())
        );
        assert_eq!(store.stored_item_ids().await.unwrap(), [item]);
        // A tombstone is not deleted again.
        assert_eq!(
            store
                .delete_timestamp(item, Introduction, None)
                .await
                .unwrap(),
            0
        );

        let written = store
            .update_timestamp(seg(1, Introduction, start, end, false))
            .await
            .unwrap();
        assert_eq!(written, stored);
        let active = store.segments(item).await.unwrap();
        assert_eq!(active.len(), usize::from(stored), "{active:?}");
    }

    /// `ModeErase_KeptTombstoneKeepsRefusingReDetections_UserSegmentsStayEitherWay`,
    /// and the same for an item erase (12.0's `EraseItemsAsync`): user
    /// segments stay either way, a kept tombstone goes on refusing a shifted
    /// re-detection, an erased one lets detection store the range again.
    #[rstest::rstest]
    #[case::kept(false)]
    #[case::erased(true)]
    #[tokio::test]
    async fn an_erase_keeps_or_erases_tombstones(#[case] erase_tombstones: bool) {
        use AnalysisMode::{Credits, Introduction};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let user = seg(1, Credits, 900.0, 960.0, true);
        for segment in [
            seg(1, Introduction, 10.0, 60.0, false),
            seg(2, Credits, 100.0, 130.0, false),
            user.clone(),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        store.delete_timestamp(a, Introduction, None).await.unwrap();
        store
            .delete_timestamp(b, Credits, Some((100.0, 130.0)))
            .await
            .unwrap();

        let kept = store
            .delete_mode(Introduction, erase_tombstones)
            .await
            .unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(
            store
                .forget_items(&[a, b], erase_tombstones, true)
                .await
                .unwrap(),
            u64::from(erase_tombstones),
            "the item erase counts the tombstone it erases"
        );
        assert_eq!(store.segments(a).await.unwrap(), [user]);
        for again in [
            seg(1, Introduction, 12.0, 61.0, false),
            seg(2, Credits, 102.0, 131.0, false),
        ] {
            assert_eq!(
                store.update_timestamp(again.clone()).await.unwrap(),
                erase_tombstones,
                "{again:?}"
            );
        }
    }

    /// A user's segment on exactly a deleted range takes the tombstone's place
    /// (12.0's `PromoteToUser` of the suppressed row): deleted in turn, it
    /// leaves nothing refusing the range.
    #[tokio::test]
    async fn a_users_segment_on_a_deleted_range_replaces_its_tombstone() {
        use AnalysisMode::Introduction;
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(1);
        store
            .update_timestamp(seg(1, Introduction, 10.0, 60.0, false))
            .await
            .unwrap();
        store
            .delete_timestamp(item, Introduction, None)
            .await
            .unwrap();
        assert!(
            store
                .update_timestamp(seg(1, Introduction, 10.0, 60.0, true))
                .await
                .unwrap()
        );
        assert_eq!(
            tier_rows(&store).await,
            [("segment".to_owned(), 10.0, true)]
        );
        store
            .delete_timestamp(item, Introduction, None)
            .await
            .unwrap();
        assert!(tier_rows(&store).await.is_empty(), "a user's goes for good");
        assert!(
            store
                .update_timestamp(seg(1, Introduction, 12.0, 61.0, false))
                .await
                .unwrap()
        );
    }

    /// The provenance rules of a preview derived from the credits, on
    /// `store`: the Preview pass's stale cleanup leaves it alone and the
    /// Credits pass's judges and re-stamps it (12.0's
    /// `CleanStaleAutomaticSegmentsAsync`, `UpgradeAnalysisHashAsync`);
    /// `ClearCreditsDerivedPreviewsAsync` deletes only derived previews and
    /// reopens only their episodes' Preview (`fe9ada2`); a user's change to
    /// an episode's Credits reopens its Preview and a disable does not
    /// (`TestSegmentChange.CreditsEdit_ReopensPreview_ButHidingOrShowingTheItemDoesNot`,
    /// `1433a8d`).
    #[allow(clippy::too_many_lines)] // one scenario, step by step
    async fn derived_preview_rules(store: &dyn IntroSkipperStore) {
        use AnalysisMode::{Credits, Preview};
        let season = Uuid::from_u128(9);
        let (one, two, three) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let row = |item: u128, mode, (start, end), source, hash: &str| StoredSegment {
            item_id: Uuid::from_u128(item),
            mode,
            start,
            end,
            is_user_provided: false,
            source,
            config_hash: hash.to_owned(),
        };
        for segment in [
            row(
                1,
                Credits,
                (1200.0, 1260.0),
                SegmentSource::BlackFrame,
                "credits",
            ),
            row(
                1,
                Preview,
                (1260.0, 1320.0),
                SegmentSource::CreditsDerived,
                "credits",
            ),
            row(
                2,
                Credits,
                (1200.0, 1250.0),
                SegmentSource::BlackFrame,
                "credits",
            ),
            row(
                2,
                Preview,
                (1250.0, 1320.0),
                SegmentSource::Chapter,
                "preview",
            ),
            row(
                3,
                Credits,
                (1200.0, 1250.0),
                SegmentSource::BlackFrame,
                "credits",
            ),
        ] {
            assert!(store.update_timestamp(segment).await.unwrap());
        }
        let all = [one, two, three];
        let listed = |mode| async move {
            let mut ids: Vec<Uuid> = records_of(store, &all)
                .await
                .into_keys()
                .filter(|(_, of)| *of == mode)
                .map(|(id, _)| id)
                .collect();
            ids.sort_unstable();
            ids
        };
        let previews = || async {
            let mut rows = Vec::new();
            for id in all {
                rows.extend(
                    store
                        .segments(id)
                        .await
                        .unwrap()
                        .into_iter()
                        .filter(|s| s.mode == Preview)
                        .map(|s| (s.item_id, s.source, s.config_hash)),
                );
            }
            rows
        };
        let recorded: Vec<(Uuid, Option<i64>)> = all.iter().map(|id| (*id, None)).collect();
        for (mode, hash) in [(Credits, "credits"), (Preview, "h")] {
            store
                .mark_analyzed(mode, &recorded, hash, "K")
                .await
                .unwrap();
        }

        // The Preview pass deletes the stale chapter preview, not the derived one.
        assert_eq!(
            store
                .clean_stale_automatic(&all, Preview, "preview2")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            previews().await,
            [(one, SegmentSource::CreditsDerived, "credits".to_owned())]
        );
        // The Credits pass re-stamps it with its credits, and judges it.
        store
            .upgrade_analysis_hash(Credits, &[one], "credits", "credits2")
            .await
            .unwrap();
        assert_eq!(
            previews().await,
            [(one, SegmentSource::CreditsDerived, "credits2".to_owned())]
        );
        store
            .update_timestamp(row(
                2,
                Preview,
                (1250.0, 1320.0),
                SegmentSource::Chapter,
                "p",
            ))
            .await
            .unwrap();
        assert_eq!(
            store
                .clean_stale_automatic(&[one, two], Credits, "credits3")
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            previews().await,
            [(two, SegmentSource::Chapter, "p".to_owned())]
        );

        // Only a derived preview is cleared, and only its episode reopens.
        store
            .update_timestamp(row(
                1,
                Preview,
                (1260.0, 1320.0),
                SegmentSource::CreditsDerived,
                "c",
            ))
            .await
            .unwrap();
        assert_eq!(store.clear_derived_previews(&all).await.unwrap(), [one]);
        assert_eq!(
            previews().await,
            [(two, SegmentSource::Chapter, "p".to_owned())]
        );
        assert_eq!(listed(Preview).await, [two, three]);
        assert_eq!(listed(Credits).await, [one, two, three]);
        assert_eq!(
            store.clear_derived_previews(&all).await.unwrap(),
            Vec::<Uuid>::new()
        );

        // A disable changes no credits; a user's credits and a deleted
        // automatic credits row each reopen their episode's Preview.
        store.set_excluded(season, two, true).await.unwrap();
        store.set_excluded(season, two, false).await.unwrap();
        assert_eq!(listed(Preview).await, [two, three]);
        let mut user = row(2, Credits, (1190.0, 1255.0), SegmentSource::User, "");
        user.is_user_provided = true;
        assert!(store.update_timestamp(user).await.unwrap());
        assert_eq!(listed(Preview).await, [three]);
        assert_eq!(
            store.delete_timestamp(three, Credits, None).await.unwrap(),
            1
        );
        assert_eq!(listed(Preview).await, Vec::<Uuid>::new());
        assert_eq!(listed(Credits).await, [one, two, three]);
    }

    #[tokio::test]
    async fn derived_previews_follow_their_credits() {
        derived_preview_rules(&FerrofinIntroSkipperStore::new(test_db().await)).await;
        derived_preview_rules(
            &ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default(),
        )
        .await;
    }

    /// `DeleteSegmentsByModeAsync_ReopensCreditsForPreservedCreditsDerivedRows`
    /// on `store`, with an active derived preview beside the tombstoned one:
    /// erasing Preview reopens the Credits of the episodes whose preview came
    /// from the credits, a kept tombstone's too, since only the credits pass
    /// makes those rows again. An episode with a chapter preview keeps its
    /// Credits record.
    async fn erasing_derived_previews(store: &dyn IntroSkipperStore) {
        use AnalysisMode::{Credits, Preview};
        let (one, two, three) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let all = [one, two, three];
        for (item, source) in [
            (1, SegmentSource::CreditsDerived),
            (2, SegmentSource::CreditsDerived),
            (3, SegmentSource::Chapter),
        ] {
            let preview = StoredSegment {
                source,
                config_hash: "credits-hash".to_owned(),
                ..seg(item, Preview, 10.0, 20.0, false)
            };
            assert!(store.update_timestamp(preview).await.unwrap());
        }
        assert_eq!(store.delete_timestamp(two, Preview, None).await.unwrap(), 1);
        let recorded: Vec<(Uuid, Option<i64>)> = all.iter().map(|id| (*id, None)).collect();
        for mode in [Credits, Preview] {
            store
                .mark_analyzed(mode, &recorded, "credits-hash", "K")
                .await
                .unwrap();
        }

        store.delete_mode(Preview, false).await.unwrap();

        let mut left: Vec<(Uuid, AnalysisMode)> =
            records_of(store, &all).await.into_keys().collect();
        left.sort_unstable_by_key(|(id, mode)| (*id, mode.value()));
        assert_eq!(left, [(three, Credits)]);
        // The kept tombstone goes on refusing its range.
        let again = StoredSegment {
            source: SegmentSource::CreditsDerived,
            ..seg(2, Preview, 10.0, 20.0, false)
        };
        assert!(!store.update_timestamp(again).await.unwrap());
    }

    #[tokio::test]
    async fn erasing_preview_reopens_the_credits_it_came_from() {
        erasing_derived_previews(&FerrofinIntroSkipperStore::new(test_db().await)).await;
        erasing_derived_previews(
            &ferrofin_traits::intro_skipper::InMemoryIntroSkipperStore::default(),
        )
        .await;
    }

    /// The segment editor's changes (12.0's `ApplyChangeAsync`): one plan
    /// over the item's rows, applied in its transaction. A re-type keeps the
    /// analysed segment's range as a tombstone under its row's id, a restore
    /// brings it back analysed with its source, and other items are untouched.
    #[tokio::test]
    async fn an_editor_change_applies_to_the_rows_it_was_planned_on() {
        use AnalysisMode::{Commercial, Introduction, Recap};
        use ferrofin_traits::intro_skipper::{EditOutcome, SegmentEdit, plan_edit, segment_id};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(1);
        for segment in [
            seg(1, Introduction, 10.0, 60.0, false),
            seg(1, Commercial, 100.0, 120.0, false),
            seg(2, Introduction, 10.0, 60.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        let id: i64 = sql::query_scalar(
            r#"SELECT "Id" FROM "FerrofinIntroSkipperSegments" WHERE "ItemId" = ?1 AND "Type" = 0"#,
        )
        .bind(item.to_string())
        .fetch_one(store.db.pool())
        .await
        .unwrap();
        let intro = seg(1, Introduction, 10.0, 60.0, false);
        let retype = SegmentEdit::Update {
            id: segment_id(&intro),
            mode: Some(Recap),
            start: 10.0,
            end: 60.0,
        };
        let seen = store
            .change_segments(item, &|rows| plan_edit(rows, item, &retype).change)
            .await
            .unwrap();
        assert_eq!(seen.segments.len(), 2, "{seen:?}");
        let rows = store.item_rows(item).await.unwrap();
        assert_eq!(rows.tombstones, std::slice::from_ref(&intro));
        let mut kept: Vec<_> = rows
            .segments
            .iter()
            .map(|s| (s.mode, s.is_user_provided, s.source))
            .collect();
        kept.sort_by_key(|k| k.0.value());
        assert_eq!(
            kept,
            [
                (Recap, true, SegmentSource::User),
                (Commercial, false, SegmentSource::Chromaprint)
            ]
        );
        let tombstone_id: i64 =
            sql::query_scalar(r#"SELECT "Id" FROM "FerrofinIntroSkipperTombstones""#)
                .fetch_one(store.db.pool())
                .await
                .unwrap();
        assert_eq!(tombstone_id, id, "a tombstone keeps its row's id");

        let restore = SegmentEdit::Restore {
            id: segment_id(&intro),
        };
        let seen = store
            .change_segments(item, &|rows| plan_edit(rows, item, &restore).change)
            .await
            .unwrap();
        assert!(matches!(
            plan_edit(&seen, item, &restore).outcome,
            EditOutcome::Changed(_)
        ));
        let rows = store.item_rows(item).await.unwrap();
        assert!(rows.tombstones.is_empty(), "{rows:?}");
        assert!(rows.segments.contains(&StoredSegment {
            config_hash: String::new(),
            ..intro
        }));
        assert_eq!(rows.segments.len(), 3);
        assert_eq!(
            store.segments(Uuid::from_u128(2)).await.unwrap(),
            [seg(2, Introduction, 10.0, 60.0, false)]
        );
    }

    /// A row the version before 0057 stored names no `Source`: a user's reads
    /// as `User` by its `IsUserProvided`, an analysed one as `Unknown`; a
    /// stored source reads back.
    #[tokio::test]
    async fn sources_read_back_and_rows_without_one_read_by_their_flag() {
        use AnalysisMode::{Credits, Introduction, Preview};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(1);
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperSegments"
               ("ItemId", "Type", "Start", "End", "IsUserProvided", "ConfigHash")
               VALUES (?1, 0, 0, 30, 1, ''), (?1, 1, 900, 960, 0, 'h1')"#,
        )
        .bind(item.to_string())
        .execute(store.db.writer())
        .await
        .unwrap();
        let derived = StoredSegment {
            source: SegmentSource::CreditsDerived,
            ..seg(1, Preview, 960.0, 990.0, false)
        };
        store.update_timestamp(derived).await.unwrap();
        let mut sources: Vec<_> = store
            .segments(item)
            .await
            .unwrap()
            .into_iter()
            .map(|s| (s.mode, s.source))
            .collect();
        sources.sort_by_key(|(mode, _)| *mode);
        assert_eq!(
            sources,
            [
                (Introduction, SegmentSource::User),
                (Credits, SegmentSource::Unknown),
                (Preview, SegmentSource::CreditsDerived),
            ]
        );
    }

    /// `GetAnalysisOverridesAsync` / `SetAnalysisOverridesAsync`: a season
    /// without a row reads every override unset; a saved one reads back; a
    /// save without a preview choice keeps the stored one; an all-unset save
    /// clears the others but keeps the choice and the recommendation; the
    /// clean task's retain drops the rows of a season that is gone.
    #[tokio::test]
    async fn season_overrides_round_trip() {
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (season, gone) = (Uuid::from_u128(0x5ea5), Uuid::from_u128(0x5ea6));
        assert_eq!(
            store.analysis_overrides(season).await.unwrap(),
            SeasonOverrides::default()
        );
        let saved = SeasonOverrides {
            analysis_percent: Some(30),
            analysis_length_limit: Some(8),
            preview_from_credits_end: Some(true),
            preview_from_credits_end_recommended: false,
            subtitle_recap_detection: Some(false),
            subtitle_preview_detection: None,
        };
        store.set_analysis_overrides(season, &saved).await.unwrap();
        store
            .set_preview_recommendation(season, true)
            .await
            .unwrap();
        let recommended = SeasonOverrides {
            preview_from_credits_end_recommended: true,
            ..saved
        };
        assert_eq!(store.analysis_overrides(season).await.unwrap(), recommended);
        store
            .set_analysis_overrides(
                season,
                &SeasonOverrides {
                    analysis_percent: Some(20),
                    ..SeasonOverrides::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.analysis_overrides(season).await.unwrap(),
            SeasonOverrides {
                analysis_percent: Some(20),
                preview_from_credits_end: Some(true),
                preview_from_credits_end_recommended: true,
                ..SeasonOverrides::default()
            }
        );
        store
            .set_analysis_overrides(season, &SeasonOverrides::default())
            .await
            .unwrap();
        assert_eq!(
            store.analysis_overrides(season).await.unwrap(),
            SeasonOverrides {
                preview_from_credits_end: Some(true),
                preview_from_credits_end_recommended: true,
                ..SeasonOverrides::default()
            }
        );
        store.set_analysis_overrides(gone, &saved).await.unwrap();
        store.retain_seasons(&[season]).await.unwrap();
        assert_eq!(
            store.analysis_overrides(gone).await.unwrap(),
            SeasonOverrides::default()
        );
        assert_eq!(
            store
                .analysis_overrides(season)
                .await
                .unwrap()
                .preview_from_credits_end,
            Some(true)
        );
    }

    /// `CompletePreviewSettingMigrationAsync`: the seasons the plugin-wide
    /// switch enabled derive previews unless they hold a choice; once done,
    /// every other season without a choice reads as not deriving.
    #[tokio::test]
    async fn the_preview_setting_migration_completes_once() {
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (anime, chosen, other) = (
            Uuid::from_u128(0xA1),
            Uuid::from_u128(0xA2),
            Uuid::from_u128(0xA3),
        );
        let off = SeasonOverrides {
            preview_from_credits_end: Some(false),
            ..SeasonOverrides::default()
        };
        store.set_analysis_overrides(chosen, &off).await.unwrap();
        assert!(!store.preview_setting_migrated().await.unwrap());
        assert_eq!(
            store
                .analysis_overrides(other)
                .await
                .unwrap()
                .preview_from_credits_end,
            None
        );
        store
            .complete_preview_setting_migration(&[anime, chosen, anime])
            .await
            .unwrap();
        assert!(store.preview_setting_migrated().await.unwrap());
        let choice = async |season| {
            store
                .analysis_overrides(season)
                .await
                .unwrap()
                .preview_from_credits_end
        };
        assert_eq!(choice(anime).await, Some(true));
        assert_eq!(choice(chosen).await, Some(false));
        assert_eq!(choice(other).await, Some(false));
    }

    // ---- re-keys and folds ([`move_item_rows`], [`fold_item_rows`]) --------

    use crate::item_persistence_service::{RekeyKind, rekey_rows};
    use crate::test_support::seed_item;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::persistence::ItemRekey;

    /// A move or fold of `from` into `to` as the stored type of `kind`.
    fn rekey(from: Uuid, to: Uuid, kind: BaseItemKind, merged: &[Uuid]) -> ItemRekey {
        ItemRekey {
            from,
            to,
            type_name: crate::item_type_lookup::stored_type_name(kind)
                .expect("type")
                .to_owned(),
            dirs: Vec::new(),
            merged: merged.to_vec(),
            extra: false,
        }
    }

    /// `PRAGMA foreign_key_check` finds nothing.
    async fn foreign_keys_whole(db: &Database) {
        let broken: Vec<(String, i64, String, i64)> = sql::query_as("PRAGMA foreign_key_check")
            .fetch_all(db.pool())
            .await
            .expect("check");
        assert!(broken.is_empty(), "{broken:?}");
    }

    /// Every id the Intro Skipper's tables hold, in their stored spelling.
    async fn stored_spellings(db: &Database) -> Vec<String> {
        let mut ids: Vec<String> = sql::query_scalar(
            r#"SELECT "ItemId" FROM "FerrofinIntroSkipperSegments"
               UNION ALL SELECT "ItemId" FROM "FerrofinIntroSkipperTombstones"
               UNION ALL SELECT "SeasonId" FROM "FerrofinIntroSkipperDisabledEpisodes"
               UNION ALL SELECT "EpisodeId" FROM "FerrofinIntroSkipperDisabledEpisodes"
               UNION ALL SELECT "SeasonId" FROM "FerrofinIntroSkipperSeasonStates"
               UNION ALL SELECT "SeasonId" FROM "FerrofinIntroSkipperSeasonOverrides"
               UNION ALL SELECT "ItemId" FROM "FerrofinIntroSkipperAnalyzedItems"
               UNION ALL SELECT e.value FROM "FerrofinIntroSkipperSeasonStates",
                   json_each("SettledReanalysisEpisodeIds") AS e"#,
        )
        .fetch_all(db.pool())
        .await
        .expect("ids");
        ids.sort();
        ids.dedup();
        ids
    }

    /// Rewrites every stored Intro Skipper id in `BaseItems`' uppercase
    /// spelling (a row written by another tool, or before the lowercase
    /// convention).
    async fn spell_upper(db: &Database) {
        for sql in [
            r#"UPDATE "FerrofinIntroSkipperSegments" SET "ItemId" = upper("ItemId")"#,
            r#"UPDATE "FerrofinIntroSkipperTombstones" SET "ItemId" = upper("ItemId")"#,
            r#"UPDATE "FerrofinIntroSkipperDisabledEpisodes"
               SET "SeasonId" = upper("SeasonId"), "EpisodeId" = upper("EpisodeId")"#,
            r#"UPDATE "FerrofinIntroSkipperSeasonStates"
               SET "SeasonId" = upper("SeasonId"),
                   "SettledReanalysisEpisodeIds" = upper("SettledReanalysisEpisodeIds")"#,
            r#"UPDATE "FerrofinIntroSkipperAnalyzedItems" SET "ItemId" = upper("ItemId")"#,
            r#"UPDATE "FerrofinIntroSkipperSeasonOverrides" SET "SeasonId" = upper("SeasonId")"#,
        ] {
            sql::query(sql).execute(db.writer()).await.expect("upper");
        }
    }

    /// An episode that changes id (its kind changed) keeps its segments —
    /// the user's intro and the analysed credits —, its exclusion, its
    /// analysis record and its place in the season's settled list, whichever spelling they were
    /// stored in; what an older item left under the new id gives way; the
    /// season moving (a 10.11 local version re-keyed at boot,
    /// `RekeyKind::Represented`) takes its state and exclusions along.
    #[rstest::rstest]
    #[case::lowercase(false)]
    #[case::uppercase(true)]
    #[tokio::test]
    async fn a_move_carries_the_intro_skipper_rows(#[case] upper: bool) {
        use AnalysisMode::{Credits, Introduction, Recap};
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let (season, episode, other, to, new_season) = (
            Uuid::from_u128(0x5ea5),
            Uuid::from_u128(0xE1),
            Uuid::from_u128(0xE2),
            Uuid::from_u128(0xE9),
            Uuid::from_u128(0x5ea9),
        );
        seed_item(&db, season, BaseItemKind::Season).await;
        seed_item(&db, episode, BaseItemKind::Episode).await;
        seed_item(&db, other, BaseItemKind::Episode).await;
        store
            .update_timestamp(seg(0xE1, Introduction, 10.0, 40.0, true))
            .await
            .unwrap();
        store
            .update_timestamp(seg(0xE1, Credits, 1300.0, 1400.0, false))
            .await
            .unwrap();
        // Left by an item a scan pruned that once had the new id.
        store
            .update_timestamp(seg(0xE9, Recap, 0.0, 20.0, false))
            .await
            .unwrap();
        // A recap deleted from the episode, an intro from the pruned item.
        for (item, mode) in [(episode, Recap), (to, Introduction)] {
            store
                .update_timestamp(StoredSegment {
                    item_id: item,
                    ..seg(0, mode, 100.0, 130.0, false)
                })
                .await
                .unwrap();
            store.delete_timestamp(item, mode, None).await.unwrap();
        }
        store.set_excluded(season, episode, true).await.unwrap();
        store
            .set_analyzer_actions(season, &[(Credits, AnalyzerAction::BlackFrame)])
            .await
            .unwrap();
        store
            .mark_analyzed(Introduction, &[(episode, None), (other, None)], "H", "K")
            .await
            .unwrap();
        store
            .record_settled(season, &[Introduction], &[other, episode])
            .await
            .unwrap();
        let overrides = SeasonOverrides {
            analysis_percent: Some(40),
            ..SeasonOverrides::default()
        };
        store
            .set_analysis_overrides(season, &overrides)
            .await
            .unwrap();
        if upper {
            spell_upper(&db).await;
        }
        // A delete of a published segment the episode still owes.
        let owed = PublishedDelete {
            id: Uuid::from_u128(0xD1),
            kind: ferrofin_model::media_segments::MediaSegmentType::Intro,
            start: 0,
            end: 10,
        };
        store
            .change_segments(episode, &|_| SegmentChange {
                unpublish: vec![owed],
                republish: true,
                ..SegmentChange::default()
            })
            .await
            .unwrap();

        let done = rekey_rows(
            &db,
            &[rekey(episode, to, BaseItemKind::Movie, &[])],
            RekeyKind::Changed,
        )
        .await
        .expect("move");
        assert_eq!(done.len(), 1);
        foreign_keys_whole(&db).await;
        // The publishing it owed moved with it, onto the pruned item's.
        assert_eq!(store.projection_work(episode).await.unwrap(), None);
        let owed_now = store.projection_work(to).await.unwrap().expect("moved");
        assert_eq!(owed_now.deletes, [owed]);
        assert_eq!(owed_now.next_attempt, None);

        let segments = store.segments(episode).await.unwrap();
        assert!(segments.is_empty(), "{segments:?}");
        let mut moved = store.segments(to).await.unwrap();
        moved.sort_by_key(|s| s.mode.value());
        assert_eq!(
            moved
                .iter()
                .map(|s| (s.mode, s.start, s.is_user_provided))
                .collect::<Vec<_>>(),
            vec![(Introduction, 10.0, true), (Credits, 1300.0, false)],
            "the episode's own; the pruned item's recap gave way"
        );
        let tombstones: Vec<(String, i32)> =
            sql::query_as(r#"SELECT "ItemId", "Type" FROM "FerrofinIntroSkipperTombstones""#)
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(tombstones, [(to.to_string(), Recap.value())]);
        // The list keeps its order.
        let listed: String = sql::query_scalar(
            r#"SELECT "SettledReanalysisEpisodeIds" FROM "FerrofinIntroSkipperSeasonStates"
               WHERE "Type" = 0"#,
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        let other_spelled = if upper {
            other.to_string().to_uppercase()
        } else {
            other.to_string()
        };
        assert_eq!(listed, format!(r#"["{other_spelled}","{to}"]"#));

        // The season itself moves (the boot repair's re-key), and is then
        // read in the store's spelling.
        let done = rekey_rows(
            &db,
            &[rekey(season, new_season, BaseItemKind::Season, &[])],
            RekeyKind::Represented,
        )
        .await
        .expect("move season");
        assert_eq!(done.len(), 1);
        foreign_keys_whole(&db).await;
        assert!(store.season_states(season).await.unwrap().is_empty());
        assert!(store.excluded_episodes(season).await.unwrap().is_empty());
        let states = store.season_states(new_season).await.unwrap();
        assert_eq!(states[&Credits].action, AnalyzerAction::BlackFrame);
        // The moved record names `to`; the other episode's is untouched.
        let mut recorded: Vec<(String, i32)> =
            sql::query_as(r#"SELECT "ItemId", "Type" FROM "FerrofinIntroSkipperAnalyzedItems""#)
                .fetch_all(db.pool())
                .await
                .unwrap();
        recorded.sort_unstable_by_key(|(id, _)| id.to_lowercase());
        assert_eq!(
            recorded,
            [
                (other_spelled.clone(), Introduction.value()),
                (to.to_string(), Introduction.value())
            ]
        );
        assert_eq!(
            states[&Introduction].settled_episode_ids,
            HashSet::from([to, other])
        );
        assert_eq!(
            store.excluded_episodes(new_season).await.unwrap(),
            HashSet::from([to])
        );
        assert_eq!(
            store.analysis_overrides(new_season).await.unwrap(),
            overrides
        );
        assert_eq!(
            store.analysis_overrides(season).await.unwrap(),
            SeasonOverrides::default()
        );
        // Every id the moves wrote is in the store's lowercase spelling.
        for id in [to, new_season] {
            assert!(stored_spellings(&db).await.contains(&id.to_string()));
        }
    }

    /// A folded season's overrides fill the kept season when it has none,
    /// and give way whole to the kept season's own.
    #[tokio::test]
    async fn a_fold_keeps_the_kept_seasons_overrides() {
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let ids = [0x5C1, 0x5C2, 0x5C3, 0x5C4].map(Uuid::from_u128);
        for id in ids {
            seed_item(&db, id, BaseItemKind::Season).await;
        }
        let [bare, lost, owned, overridden] = ids;
        let percent = |p| SeasonOverrides {
            analysis_percent: Some(p),
            ..SeasonOverrides::default()
        };
        for (season, p) in [(lost, 10), (owned, 20), (overridden, 30)] {
            store
                .set_analysis_overrides(season, &percent(p))
                .await
                .unwrap();
        }
        rekey_rows(
            &db,
            &[
                rekey(bare, bare, BaseItemKind::Season, &[lost]),
                rekey(owned, owned, BaseItemKind::Season, &[overridden]),
            ],
            RekeyKind::Changed,
        )
        .await
        .expect("fold");
        foreign_keys_whole(&db).await;
        assert_eq!(store.analysis_overrides(bare).await.unwrap(), percent(10));
        assert_eq!(store.analysis_overrides(owned).await.unwrap(), percent(20));
        for gone in [lost, overridden] {
            assert_eq!(
                store.analysis_overrides(gone).await.unwrap(),
                SeasonOverrides::default()
            );
        }
    }

    /// A fold keeps, per mode, the kept row's segment — unless only the
    /// loser's was set by the user — and takes the loser's for a mode the
    /// kept row has none of; the loser's exclusion carries; a folded season
    /// keeps the kept season's state but takes the analyzer action the user
    /// chose on the loser over a default; per mode the kept item's record
    /// wins.
    #[tokio::test]
    async fn a_fold_keeps_the_right_intro_skipper_rows() {
        use AnalysisMode::{Credits, Introduction, Recap};
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let (kept, loser, kept_season, lost_season) = (
            Uuid::from_u128(0xC1),
            Uuid::from_u128(0xC2),
            Uuid::from_u128(0x5C1),
            Uuid::from_u128(0x5C2),
        );
        for (id, kind) in [
            (kept, BaseItemKind::Episode),
            (loser, BaseItemKind::Episode),
            (kept_season, BaseItemKind::Season),
            (lost_season, BaseItemKind::Season),
        ] {
            seed_item(&db, id, kind).await;
        }
        for segment in [
            seg(0xC1, Introduction, 10.0, 40.0, false),
            seg(0xC1, Credits, 1000.0, 1100.0, true),
            seg(0xC2, Introduction, 12.0, 42.0, true),
            seg(0xC2, Credits, 900.0, 950.0, false),
            seg(0xC2, Recap, 0.0, 5.0, false),
        ] {
            assert!(store.update_timestamp(segment).await.unwrap());
        }
        store.set_excluded(lost_season, loser, true).await.unwrap();
        store
            .mark_analyzed(Introduction, &[(kept, None)], "H", "K")
            .await
            .unwrap();
        store
            .mark_analyzed(Introduction, &[(loser, None)], "old", "K")
            .await
            .unwrap();
        store
            .set_analyzer_actions(lost_season, &[(Introduction, AnalyzerAction::None)])
            .await
            .unwrap();
        store
            .mark_analyzed(Credits, &[(loser, None)], "C", "K")
            .await
            .unwrap();

        let done = rekey_rows(
            &db,
            &[
                rekey(kept, kept, BaseItemKind::Episode, &[loser]),
                rekey(
                    kept_season,
                    kept_season,
                    BaseItemKind::Season,
                    &[lost_season],
                ),
            ],
            RekeyKind::Changed,
        )
        .await
        .expect("fold");
        assert_eq!(done.len(), 2);
        foreign_keys_whole(&db).await;

        let found = store.segments(loser).await.unwrap();
        assert!(found.is_empty(), "{found:?}");
        let mut segments = store.segments(kept).await.unwrap();
        segments.sort_by_key(|s| s.mode.value());
        assert_eq!(
            segments
                .iter()
                .map(|s| (s.mode, s.start, s.is_user_provided))
                .collect::<Vec<_>>(),
            vec![
                (Introduction, 12.0, true),
                (Credits, 1000.0, true),
                (Recap, 0.0, false),
            ]
        );
        assert_eq!(
            store.excluded_episodes(kept_season).await.unwrap(),
            HashSet::from([kept])
        );
        assert!(store.season_states(lost_season).await.unwrap().is_empty());
        let states = store.season_states(kept_season).await.unwrap();
        assert_eq!(states[&Introduction].action, AnalyzerAction::None);
        // Per mode the kept item's record wins; the loser's other one joins.
        let mut recorded: Vec<((Uuid, AnalysisMode), String)> = records_of(&store, &[kept, loser])
            .await
            .into_iter()
            .map(|(key, r)| (key, r.0))
            .collect();
        recorded.sort_unstable_by_key(|((_, mode), _)| mode.value());
        assert_eq!(
            recorded,
            [
                ((kept, Introduction), "H".to_owned()),
                ((kept, Credits), "C".to_owned())
            ]
        );
    }

    /// Merges a season with an action under both spellings of its id into one with
    /// the default action, which it returns.
    async fn fold_two_actions(db: &Database, upper_first: bool, actions: [i32; 2]) -> Uuid {
        let (merged, kept) = (Uuid::from_u128(0x5E1), Uuid::from_u128(0x5E9));
        let (lower, upper) = spellings(merged);
        let mut rows = [
            (lower, actions[0]),
            (upper, actions[1]),
            (kept.to_string(), 0),
        ];
        if upper_first {
            rows.swap(0, 1);
        }
        for (id, action) in rows {
            sql::query(
                r#"INSERT INTO "FerrofinIntroSkipperSeasonStates" ("SeasonId", "Type", "Action")
                   VALUES (?1, 0, ?2)"#,
            )
            .bind(id)
            .bind(action)
            .execute(db.writer())
            .await
            .expect("state");
        }
        let mut tx = db.writer().begin_write().await.expect("begin");
        fold_item_rows(&mut tx, merged, kept, false)
            .await
            .expect("fold");
        tx.commit().await.expect("commit");
        kept
    }

    /// The action a fold takes for the kept season's default is the lowercase
    /// row's too.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_fold_takes_the_action_of_the_lowercase_row(
        #[values(false, true)] upper_first: bool,
        #[values([1, 2], [2, 1])] actions: [i32; 2],
    ) {
        let db = test_db().await;
        let kept = fold_two_actions(&db, upper_first, actions).await;
        let rows: Vec<(String, i32)> =
            sql::query_as(r#"SELECT "SeasonId", "Action" FROM "FerrofinIntroSkipperSeasonStates""#)
                .fetch_all(db.pool())
                .await
                .expect("rows");
        assert_eq!(rows, [(kept.to_string(), actions[0])]);
    }

    /// Inserts a segment row as written, `item_id` in the spelling given.
    async fn raw_segment(db: &Database, item_id: &str, mode: AnalysisMode, start: f64) {
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperSegments" ("ItemId", "Type", "Start", "End")
               VALUES (?1, ?2, ?3, ?3 + 30)"#,
        )
        .bind(item_id)
        .bind(mode.value())
        .bind(start)
        .execute(db.writer())
        .await
        .expect("segment");
    }

    /// The kept row's own rows stored in both spellings end in the store's
    /// lowercase one, the lowercase row winning a mode both hold; what the
    /// loser carries joins them; no id stays upper-case.
    #[tokio::test]
    async fn a_fold_lowercases_the_kept_rows() {
        use AnalysisMode::{Credits, Introduction, Recap};
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let (kept, loser, season) = (
            Uuid::from_u128(0xD1),
            Uuid::from_u128(0xD2),
            Uuid::from_u128(0x5D1),
        );
        for (id, kind) in [
            (kept, BaseItemKind::Episode),
            (loser, BaseItemKind::Episode),
            (season, BaseItemKind::Season),
        ] {
            seed_item(&db, id, kind).await;
        }
        let upper = kept.to_string().to_uppercase();
        raw_segment(&db, &kept.to_string(), Introduction, 10.0).await;
        raw_segment(&db, &upper, Introduction, 99.0).await;
        raw_segment(&db, &upper, Credits, 1200.0).await;
        raw_segment(&db, &loser.to_string(), Recap, 0.0).await;
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperDisabledEpisodes" ("SeasonId", "EpisodeId")
               VALUES (?1, ?2)"#,
        )
        .bind(season.to_string())
        .bind(&upper)
        .execute(db.writer())
        .await
        .expect("exclusion");

        let done = rekey_rows(
            &db,
            &[rekey(kept, kept, BaseItemKind::Episode, &[loser])],
            RekeyKind::Changed,
        )
        .await
        .expect("fold");
        assert_eq!(done.len(), 1);
        let mut segments = store.segments(kept).await.unwrap();
        segments.sort_by_key(|s| s.mode.value());
        assert_eq!(
            segments
                .iter()
                .map(|s| (s.mode, s.start))
                .collect::<Vec<_>>(),
            vec![(Introduction, 10.0), (Credits, 1200.0), (Recap, 0.0)]
        );
        assert_eq!(
            store.excluded_episodes(season).await.unwrap(),
            HashSet::from([kept])
        );
        let spellings = stored_spellings(&db).await;
        assert!(!spellings.contains(&upper), "{spellings:?}");
    }

    /// An id with no letter has one spelling: its rows are not the upper-case
    /// ones of another.
    #[tokio::test]
    async fn a_fold_keeps_the_rows_of_an_id_with_no_letter() {
        use AnalysisMode::{Credits, Introduction};
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let (kept, loser) = (Uuid::from_u128(0x11), Uuid::from_u128(0x22));
        for id in [kept, loser] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        raw_segment(&db, &kept.to_string(), Introduction, 10.0).await;
        raw_segment(&db, &loser.to_string(), Credits, 1200.0).await;
        store
            .mark_analyzed(Introduction, &[(kept, Some(7))], "c", "k")
            .await
            .unwrap();
        // A movie is its own season.
        store.set_excluded(kept, kept, true).await.unwrap();
        store
            .set_analyzer_actions(kept, &[(Introduction, AnalyzerAction::Chapter)])
            .await
            .unwrap();
        store.set_preview_recommendation(kept, true).await.unwrap();

        let done = rekey_rows(
            &db,
            &[rekey(kept, kept, BaseItemKind::Movie, &[loser])],
            RekeyKind::Changed,
        )
        .await
        .expect("fold");
        assert_eq!(done.len(), 1);
        let mut segments = store.segments(kept).await.unwrap();
        segments.sort_by_key(|s| s.mode.value());
        assert_eq!(
            segments.iter().map(|s| s.mode).collect::<Vec<_>>(),
            [Introduction, Credits]
        );
        assert_eq!(records_of(&store, &[kept]).await.len(), 1);
        assert_eq!(
            store.excluded_episodes(kept).await.unwrap(),
            HashSet::from([kept])
        );
        assert_eq!(
            store.analyzer_actions(kept).await.unwrap()[&Introduction],
            AnalyzerAction::Chapter
        );
        let overrides = store.analysis_overrides(kept).await.unwrap();
        assert!(overrides.preview_from_credits_end_recommended);
    }

    /// One row of `id`, as written, in each table with a primary key on the id:
    /// a record, a mode's state, a season's overrides, and an exclusion as the
    /// episode and as the season. `mark` tells it from another's.
    async fn raw_rows(db: &Database, id: &str, mark: i32) {
        for sql in [
            r#"INSERT INTO "FerrofinIntroSkipperAnalyzedItems" ("ItemId", "Type", "ConfigHash")
               VALUES (?1, 0, 'c' || ?2)"#,
            r#"INSERT INTO "FerrofinIntroSkipperSeasonStates" ("SeasonId", "Type", "Action")
               VALUES (?1, 0, ?2)"#,
            r#"INSERT INTO "FerrofinIntroSkipperSeasonOverrides" ("SeasonId", "AnalysisPercent")
               VALUES (?1, ?2)"#,
        ] {
            sql::query(sql)
                .bind(id)
                .bind(mark)
                .execute(db.writer())
                .await
                .expect(sql);
        }
        for sql in [
            r#"INSERT INTO "FerrofinIntroSkipperDisabledEpisodes" ("SeasonId", "EpisodeId")
               VALUES ('a season', ?1)"#,
            r#"INSERT INTO "FerrofinIntroSkipperDisabledEpisodes" ("SeasonId", "EpisodeId")
               VALUES (?1, 'an episode')"#,
        ] {
            sql::query(sql)
                .bind(id)
                .execute(db.writer())
                .await
                .expect(sql);
        }
    }

    /// The rows of those tables: the table's initial, the id and the mark, or an
    /// exclusion's season and episode.
    async fn read_raw_rows(db: &Database) -> Vec<(String, String, String)> {
        sql::query_as(
            r#"SELECT 'a' AS "T", "ItemId" AS "Id", "ConfigHash" AS "Mark"
                   FROM "FerrofinIntroSkipperAnalyzedItems"
               UNION ALL SELECT 's', "SeasonId", 'c' || "Action"
                   FROM "FerrofinIntroSkipperSeasonStates"
               UNION ALL SELECT 'o', "SeasonId", 'c' || "AnalysisPercent"
                   FROM "FerrofinIntroSkipperSeasonOverrides"
               UNION ALL SELECT 'd', "SeasonId", "EpisodeId"
                   FROM "FerrofinIntroSkipperDisabledEpisodes"
               ORDER BY 1, 2, 3"#,
        )
        .fetch_all(db.pool())
        .await
        .expect("rows")
    }

    /// Stores rows of an item in both spellings, and of the target in those that
    /// `target` says (lowercase, upper case), moves the item to the target and
    /// returns the target.
    async fn carry_both_spellings(db: &Database, upper_first: bool, target: [bool; 2]) -> Uuid {
        let (from, to) = (Uuid::from_u128(0xE1), Uuid::from_u128(0xE9));
        let (from_rows, to_rows) = (spellings(from), spellings(to));
        let mut rows = vec![(from_rows.0, 1), (from_rows.1, 2)];
        if upper_first {
            rows.reverse();
        }
        rows.extend(target[0].then_some((to_rows.0, 3)));
        rows.extend(target[1].then_some((to_rows.1, 4)));
        for (id, mark) in rows {
            raw_rows(db, &id, mark).await;
        }
        let mut tx = db.writer().begin_write().await.expect("begin");
        carry_rows(&mut tx, from, to, false).await.expect("carry");
        tx.commit().await.expect("commit");
        to
    }

    /// Of an item's rows in both spellings that meet on one key, the lowercase one
    /// is kept, whichever was stored first. A row of the target is kept before
    /// both, in either spelling.
    #[rstest::rstest]
    #[tokio::test]
    async fn the_lowercase_row_of_two_spellings_is_kept(
        #[values(false, true)] upper_first: bool,
        #[values([false, false], [true, false], [false, true], [true, true])] target: [bool; 2],
    ) {
        let db = test_db().await;
        let to = carry_both_spellings(&db, upper_first, target).await;
        let to = to.to_string();
        let mark = match target {
            [true, _] => "c3",
            [false, true] => "c4",
            [false, false] => "c1",
        };
        let row = |table: &str, id: &str, mark: &str| (table.into(), id.into(), mark.into());
        assert_eq!(
            read_raw_rows(&db).await,
            [
                row("a", &to, mark),
                row("d", &to, "an episode"),
                row("d", "a season", &to),
                row("o", &to, mark),
                row("s", &to, mark),
            ]
        );
    }

    /// Commercial segments are several per item (no key on `(ItemId,
    /// Type)`): a fold keeps all of the kept row's, and takes all of the
    /// loser's where the kept row has none.
    #[tokio::test]
    async fn a_fold_carries_every_commercial_segment() {
        use AnalysisMode::Commercial;
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let ids: Vec<Uuid> = (0xF1..=0xF4).map(Uuid::from_u128).collect();
        for id in &ids {
            seed_item(&db, *id, BaseItemKind::Episode).await;
        }
        // F1 keeps its two over F2's two; F3, with none, takes F4's two.
        for (item, starts) in [
            (ids[0], [600.0, 900.0]),
            (ids[1], [100.0, 200.0]),
            (ids[3], [300.0, 400.0]),
        ] {
            for start in starts {
                raw_segment(&db, &item.to_string(), Commercial, start).await;
            }
        }
        let done = rekey_rows(
            &db,
            &[
                rekey(ids[0], ids[0], BaseItemKind::Episode, &[ids[1]]),
                rekey(ids[2], ids[2], BaseItemKind::Episode, &[ids[3]]),
            ],
            RekeyKind::Changed,
        )
        .await
        .expect("fold");
        assert_eq!(done.len(), 2);
        for (item, expected) in [(ids[0], [600.0, 900.0]), (ids[2], [300.0, 400.0])] {
            let mut starts: Vec<f64> = store
                .segments(item)
                .await
                .unwrap()
                .iter()
                .map(|s| s.start)
                .collect();
            starts.sort_by(f64::total_cmp);
            assert_eq!(starts, expected);
        }
        for gone in [ids[1], ids[3]] {
            let segments = store.segments(gone).await.unwrap();
            assert!(segments.is_empty(), "{segments:?}");
        }
    }

    /// Only an episode or a movie (or a video that becomes one) is named in
    /// the settled lists: a season's move rewrites none of them.
    #[rstest::rstest]
    #[case("MediaBrowser.Controller.Entities.TV.Episode", true)]
    #[case("MediaBrowser.Controller.Entities.Movies.Movie", true)]
    #[case("MediaBrowser.Controller.Entities.Video", true)]
    #[case("MediaBrowser.Controller.Entities.TV.Season", false)]
    #[case("MediaBrowser.Controller.Entities.TV.Series", false)]
    fn only_episodes_and_movies_are_listed(#[case] type_name: &str, #[case] listed: bool) {
        assert_eq!(listable_type(type_name), listed);
    }

    #[tokio::test]
    async fn a_season_move_leaves_the_lists_alone() {
        use AnalysisMode::Introduction;
        let db = test_db().await;
        let store = FerrofinIntroSkipperStore::new(db.clone());
        let (season, to, holder) = (
            Uuid::from_u128(0x5E1),
            Uuid::from_u128(0x5E2),
            Uuid::from_u128(0x5E3),
        );
        seed_item(&db, season, BaseItemKind::Season).await;
        // A list naming the season's id (no list does): not rewritten.
        store
            .record_settled(holder, &[Introduction], &[season])
            .await
            .unwrap();
        let done = rekey_rows(
            &db,
            &[rekey(season, to, BaseItemKind::Season, &[])],
            RekeyKind::Represented,
        )
        .await
        .expect("move");
        assert_eq!(done.len(), 1);
        assert_eq!(
            store.season_states(holder).await.unwrap()[&Introduction].settled_episode_ids,
            HashSet::from([season])
        );
    }

    /// A list that is not JSON does not fail the move (it reads as empty);
    /// it is left as it is.
    #[tokio::test]
    async fn an_unreadable_list_does_not_stop_a_move() {
        let db = test_db().await;
        let (season, episode, to) = (
            Uuid::from_u128(0x5ea5),
            Uuid::from_u128(0xE1),
            Uuid::from_u128(0xE9),
        );
        seed_item(&db, episode, BaseItemKind::Episode).await;
        let garbled = format!("[{episode}");
        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperSeasonStates"
                   ("SeasonId", "Type", "SettledReanalysisEpisodeIds")
               VALUES (?1, 0, ?2)"#,
        )
        .bind(season.to_string())
        .bind(&garbled)
        .execute(db.writer())
        .await
        .unwrap();
        let done = rekey_rows(
            &db,
            &[rekey(episode, to, BaseItemKind::Movie, &[])],
            RekeyKind::Changed,
        )
        .await
        .expect("move");
        assert_eq!(done.len(), 1);
        let listed: String = sql::query_scalar(
            r#"SELECT "SettledReanalysisEpisodeIds" FROM "FerrofinIntroSkipperSeasonStates""#,
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(listed, garbled);
    }

    // ---- the projection journal (12.0's `TestServableWriteJournaling`,
    // `TestSegmentChange`'s journal cases) ------------------------------------

    /// The journaled items, by id.
    async fn queued(store: &FerrofinIntroSkipperStore) -> Vec<Uuid> {
        store.projection_items(None).await.unwrap()
    }

    /// Retires every journaled item's work, as a publish of each would.
    async fn clear_queue(store: &FerrofinIntroSkipperStore) {
        for item in queued(store).await {
            let work = store.projection_work(item).await.unwrap().unwrap();
            assert!(
                store
                    .complete_projection(item, work.version, &work.operations)
                    .await
                    .unwrap()
            );
        }
    }

    /// 12.0's `TestServableWriteJournaling`: every write that changes what an
    /// item serves journals the item with it, and a write that changes
    /// nothing served journals nothing.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // upstream's cases, one after another
    async fn servable_writes_journal_their_items() {
        use AnalysisMode::{Credits, Introduction, Recap};
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(0x10);
        let write = |mode, start, end, hash: &'static str| {
            let store = store.clone();
            async move {
                store
                    .replace_automatic(
                        item,
                        mode,
                        &[seg(0x10, mode, start, end, false)],
                        Some(SegmentSource::Chapter),
                        hash,
                    )
                    .await
                    .unwrap()
            }
        };
        // `ReplaceAutoSegments_JournalsOnlyWhenTheImageChanges`.
        write(Introduction, 10.0, 20.0, "hash").await;
        assert_eq!(queued(&store).await, [item]);
        clear_queue(&store).await;
        write(Introduction, 10.0, 20.0, "hash-2").await;
        assert!(queued(&store).await.is_empty(), "a new hash is not served");
        store
            .update_timestamp(seg(0x10, Credits, 30.0, 40.0, true))
            .await
            .unwrap();
        clear_queue(&store).await;
        write(Credits, 30.0, 40.0, "hash").await;
        assert!(queued(&store).await.is_empty(), "a write refused whole");

        // `EraseItems_JournalsEveryAddressedItem`: rows deleted or not.
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (automatic, user, bare) = (
            Uuid::from_u128(0x11),
            Uuid::from_u128(0x12),
            Uuid::from_u128(0x13),
        );
        store
            .update_timestamp(seg(0x11, Introduction, 10.0, 20.0, false))
            .await
            .unwrap();
        store
            .update_timestamp(seg(0x12, Introduction, 10.0, 20.0, true))
            .await
            .unwrap();
        clear_queue(&store).await;
        store
            .forget_items(&[automatic, user, bare], true, true)
            .await
            .unwrap();
        let mut want = vec![automatic, user, bare];
        want.sort_unstable();
        assert_eq!(queued(&store).await, want);
        // A changed file's prune journals the items holding a segment only:
        // its scan clears their published rows itself.
        clear_queue(&store).await;
        store
            .forget_items(&[automatic, user, bare], false, false)
            .await
            .unwrap();
        assert_eq!(queued(&store).await, [user]);

        // `DeleteSegmentsByMode_JournalsEveryAffectedItem` and
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        // `…_PreservesTombstoneAndJournalsItsItemWhenRequested`: an item
        // keeping a user's segment or only a tombstone of the mode too, not
        // one without the mode.
        let (first, kept, tombstoned, untouched) = (
            Uuid::from_u128(0x21),
            Uuid::from_u128(0x22),
            Uuid::from_u128(0x23),
            Uuid::from_u128(0x24),
        );
        for segment in [
            seg(0x21, Introduction, 10.0, 20.0, false),
            seg(0x22, Introduction, 30.0, 40.0, true),
            seg(0x23, Introduction, 10.0, 20.0, false),
            seg(0x24, Credits, 50.0, 60.0, false),
        ] {
            store.update_timestamp(segment).await.unwrap();
        }
        store
            .delete_timestamp(tombstoned, Introduction, None)
            .await
            .unwrap();
        clear_queue(&store).await;
        store.delete_mode(Introduction, false).await.unwrap();
        let mut want = vec![first, kept, tombstoned];
        want.sort_unstable();
        assert_eq!(queued(&store).await, want);
        assert!(!queued(&store).await.contains(&untouched));

        // `ResetItemsForReanalysis_JournalsOnlyItemsWithDeletedRows`, and
        // the items whose automatic rows the reset keeps (one beside a
        // user's, a subtitle one of a preserved mode) journal nothing either.
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (reset, users, beside, subtitle) = (
            Uuid::from_u128(0x31),
            Uuid::from_u128(0x32),
            Uuid::from_u128(0x33),
            Uuid::from_u128(0x34),
        );
        store
            .update_timestamp(seg(0x31, Introduction, 10.0, 20.0, false))
            .await
            .unwrap();
        store
            .update_timestamp(seg(0x32, Introduction, 10.0, 20.0, true))
            .await
            .unwrap();
        let kept = [
            seg(0x33, Introduction, 30.0, 40.0, false),
            seg(0x33, Introduction, 10.0, 20.0, true),
            StoredSegment {
                source: SegmentSource::Subtitle,
                ..seg(0x34, Recap, 10.0, 20.0, false)
            },
        ];
        for row in kept {
            store
                .change_segments(row.item_id, &|_: &ItemRows| SegmentChange {
                    insert: vec![row.clone()],
                    ..SegmentChange::default()
                })
                .await
                .unwrap();
        }
        clear_queue(&store).await;
        store
            .reset_items(
                &[reset, users, beside, subtitle],
                &[Introduction, Recap],
                (&[Recap], &[]),
            )
            .await
            .unwrap();
        assert_eq!(queued(&store).await, [reset]);

        // `CleanStaleAutomaticSegments_JournalsOnlyItemsWithRemovedRows`.
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let (stale, fresh) = (Uuid::from_u128(0x41), Uuid::from_u128(0x42));
        for (id, hash) in [(stale, "old"), (fresh, "current")] {
            store
                .replace_automatic(
                    id,
                    Introduction,
                    &[StoredSegment {
                        item_id: id,
                        ..seg(0, Introduction, 10.0, 20.0, false)
                    }],
                    Some(SegmentSource::Chapter),
                    hash,
                )
                .await
                .unwrap();
        }
        clear_queue(&store).await;
        let removed = store
            .clean_stale_automatic(&[stale, fresh], Introduction, "current")
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(queued(&store).await, [stale]);

        // The toggle journals its item, changed or not (12.0's
        // `SegmentVisibilityChangeIntent`); a deleted item's too.
        clear_queue(&store).await;
        store
            .set_excluded(Uuid::from_u128(0x50), fresh, true)
            .await
            .unwrap();
        store.delete_items(&[stale]).await.unwrap();
        let mut want = vec![stale, fresh];
        want.sort_unstable();
        assert_eq!(queued(&store).await, want);
    }

    /// 12.0's `CompleteWork_AtStaleVersion_KeepsQueueRow`,
    /// `RecordFailure_AtStaleVersion_DoesNotArmBackoff` and
    /// `BulkJournaling_SupersedesRecordedBackoff`: a publish retires only the
    /// work it read, a failure is recorded only on that work, and new work is
    /// due at once whatever backoff the item earned.
    #[tokio::test]
    async fn the_journal_retires_only_the_work_a_publish_read() {
        let store = FerrofinIntroSkipperStore::new(test_db().await);
        let item = Uuid::from_u128(0x60);
        store
            .update_timestamp(seg(0x60, AnalysisMode::Introduction, 10.0, 20.0, true))
            .await
            .unwrap();
        let read = store.projection_work(item).await.unwrap().unwrap();
        assert_eq!(
            (read.version, read.attempts, read.next_attempt),
            (1, 0, None)
        );
        store.forget_items(&[item], true, true).await.unwrap();
        assert!(
            !store
                .complete_projection(item, read.version, &read.operations)
                .await
                .unwrap()
        );
        store
            .record_projection_failure(item, read.version, 1_000, "stale")
            .await
            .unwrap();
        let now = store.projection_work(item).await.unwrap().unwrap();
        assert_eq!((now.version, now.attempts, now.next_attempt), (2, 0, None));

        store
            .record_projection_failure(item, now.version, 5_000, "down")
            .await
            .unwrap();
        let failed = store.projection_work(item).await.unwrap().unwrap();
        assert_eq!(
            (
                failed.attempts,
                failed.next_attempt,
                failed.failure.as_deref()
            ),
            (1, Some(5_000), Some("down"))
        );
        assert_eq!(
            store.projection_items(Some(4_999)).await.unwrap(),
            Vec::<Uuid>::new()
        );
        assert_eq!(store.projection_items(Some(5_000)).await.unwrap(), [item]);
        assert_eq!(store.projection_items(None).await.unwrap(), [item]);

        store.forget_items(&[item], true, true).await.unwrap();
        let superseded = store.projection_work(item).await.unwrap().unwrap();
        assert_eq!(
            (
                superseded.version,
                superseded.attempts,
                superseded.next_attempt
            ),
            (3, 1, None)
        );
        assert!(
            store
                .complete_projection(item, superseded.version, &superseded.operations)
                .await
                .unwrap()
        );
        assert_eq!(store.projection_work(item).await.unwrap(), None);
    }

    /// B17: the journal is on disk, so a delete whose publish waited is
    /// still journaled after a restart, and a repeat of it is answered by
    /// it, taking no other segment (12.0's pending-operation guard; before,
    /// an in-memory record the restart forgot). A rebuild keeps it
    /// (`Rebuild_RetainsPendingWorkAndOperations`); a delete is journaled
    /// once per shape, and an unreadable one is dropped, not applied.
    #[tokio::test]
    async fn the_journal_outlives_a_restart() {
        use ferrofin_traits::intro_skipper::{EditOutcome, SegmentEdit, plan_edit};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("j.db");
        let item = Uuid::from_u128(0x70);
        let open = async || {
            FerrofinIntroSkipperStore::new(ferrofin_db::test_support::file_db(&file).await)
        };
        let store = open().await;
        let (first, other) = (
            seg(0x70, AnalysisMode::Introduction, 10.0, 20.0, true),
            seg(0x70, AnalysisMode::Introduction, 50.0, 60.0, true),
        );
        for s in [first.clone(), other.clone()] {
            store
                .change_segments(item, &|_| SegmentChange {
                    insert: vec![s.clone()],
                    ..SegmentChange::default()
                })
                .await
                .unwrap();
        }
        let published = PublishedDelete::of(&first).unwrap();
        let delete = SegmentEdit::DeletePublished {
            segment: published,
            own: true,
        };
        for _ in 0..2 {
            store
                .change_segments(item, &|rows| plan_edit(rows, item, &delete).change)
                .await
                .unwrap();
        }
        // The first took its counterpart; the second was answered by the guard.
        assert_eq!(
            store.segments(item).await.unwrap(),
            std::slice::from_ref(&other)
        );
        drop(store);

        let store = open().await;
        assert_eq!(store.projection_items(None).await.unwrap(), [item]);
        assert_eq!(store.rebuild(false).await.unwrap(), Some(0));
        let rows = store.item_rows(item).await.unwrap();
        assert_eq!(rows.unpublished, [published]);
        let again = plan_edit(&rows, item, &delete);
        assert_eq!(again.outcome, EditOutcome::Unchanged(Vec::new()));
        store
            .change_segments(item, &|rows| plan_edit(rows, item, &delete).change)
            .await
            .unwrap();
        assert_eq!(store.segments(item).await.unwrap(), [other]);

        sql::query(
            r#"INSERT INTO "FerrofinIntroSkipperProjectionOperations"
               ("ItemId", "SegmentId", "Type", "StartTicks", "EndTicks")
               VALUES (?1, 'not a guid', 5, 0, 1)"#,
        )
        .bind(item.to_string())
        .execute(store.db.pool())
        .await
        .unwrap();
        let work = store.projection_work(item).await.unwrap().unwrap();
        assert_eq!(work.deletes, [published]);
        assert_eq!(work.operations.len(), 2);
        assert!(
            store
                .complete_projection(item, work.version, &work.operations)
                .await
                .unwrap()
        );
        assert_eq!(store.projection_work(item).await.unwrap(), None);
        assert_eq!(
            store.item_rows(item).await.unwrap().unpublished,
            Vec::<PublishedDelete>::new()
        );
    }

    /// Erasing a mode, and forgetting a changed file, read the items they
    /// journal before they write, so each takes the write lock first: another
    /// process's write (the previous version in a rolling update) makes it
    /// wait. A deferred transaction failed at once with `SQLITE_BUSY`, whatever
    /// the busy timeout, or with `SQLITE_BUSY_SNAPSHOT` when the other
    /// committed after the read.
    #[rstest::rstest]
    #[case::a_mode_erased(true)]
    #[case::a_changed_file_forgotten(false)]
    #[tokio::test]
    async fn an_erase_waits_for_another_processes_write(#[case] whole_mode: bool) {
        use AnalysisMode::Introduction;
        let tmp = tempfile::tempdir().expect("tempdir");
        // A file database opened twice: two processes' connections.
        let file = tmp.path().join("erase.db");
        let db = ferrofin_db::test_support::file_db(&file).await;
        let other = ferrofin_db::test_support::file_db(&file).await;
        let store = std::sync::Arc::new(FerrofinIntroSkipperStore::new(db));
        let item = Uuid::from_u128(0x51);
        store
            .update_timestamp(seg(0x51, Introduction, 10.0, 20.0, false))
            .await
            .expect("a segment to erase");

        let mut held = other
            .writer()
            .begin_write()
            .await
            .expect("the other process writes");
        sql::query(r#"DELETE FROM "FerrofinIntroSkipperTombstones""#)
            .execute(&mut *held)
            .await
            .expect("a write");
        let mut erase = tokio::spawn({
            let store = std::sync::Arc::clone(&store);
            async move {
                if whole_mode {
                    store.delete_mode(Introduction, true).await.map(drop)
                } else {
                    store.forget_items(&[item], false, false).await.map(drop)
                }
            }
        });
        // Long enough for a deferred erase to read and fail its first write.
        if let Ok(early) =
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut erase).await
        {
            panic!("the erase went on while another process held the write lock: {early:?}");
        }
        held.commit().await.expect("commit");
        tokio::time::timeout(std::time::Duration::from_secs(20), erase)
            .await
            .expect("the erase finishes")
            .expect("join")
            .expect("the erase waits for the other write, then removes the segment");
        assert_eq!(store.segments(item).await.unwrap(), []);
    }

    /// The writes of this store run on PostgreSQL and on SQLite, and the rows
    /// they leave are compared.
    mod postgres {
        use ferrofin_db::test_support::{postgres::TestServer, rows::sorted_rows, sqlite_test_db};

        use super::*;

        /// Every row this store writes, by table.
        async fn every_row(db: &Database) -> Vec<Vec<BTreeMap<String, String>>> {
            let mut tables = Vec::new();
            for table in [
                r#"SELECT * FROM "FerrofinIntroSkipperSegments""#,
                r#"SELECT * FROM "FerrofinIntroSkipperTombstones""#,
                r#"SELECT * FROM "FerrofinIntroSkipperAnalyzedItems""#,
                r#"SELECT * FROM "FerrofinIntroSkipperDisabledEpisodes""#,
                r#"SELECT * FROM "FerrofinIntroSkipperSeasonOverrides""#,
                r#"SELECT * FROM "FerrofinIntroSkipperSeasonStates""#,
                r#"SELECT * FROM "FerrofinIntroSkipperProjectionQueue""#,
                r#"SELECT * FROM "FerrofinIntroSkipperProjectionOperations""#,
                r#"SELECT * FROM "FerrofinMeta"
                   WHERE "Key" = 'intro_skipper_preview_from_credits_end_migrated'"#,
            ] {
                tables.push(sorted_rows(db, table).await);
            }
            tables
        }

        /// Does `work` on a new database of each kind and compares every row
        /// it leaves.
        async fn leaves_the_same_rows(work: impl AsyncFn(&Database)) {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let sqlite = sqlite_test_db().await;
            work(&sqlite).await;
            let expected = every_row(&sqlite).await;
            assert!(expected.iter().any(|rows| !rows.is_empty()));
            let postgres = server.migrated().await.open().await;
            work(&postgres).await;
            assert_eq!(every_row(&postgres).await, expected);
        }

        /// Both spellings of the source, in either order, beside a row of the
        /// target or none.
        #[rstest::rstest]
        #[tokio::test]
        async fn two_spellings_move_to_one(
            #[values(false, true)] upper_first: bool,
            #[values([false, false], [true, false], [false, true], [true, true])] target: [bool; 2],
        ) {
            leaves_the_same_rows(async |db| {
                carry_both_spellings(db, upper_first, target).await;
            })
            .await;
        }

        /// A merge of a season with an action under both spellings, stored in
        /// either order.
        #[rstest::rstest]
        #[tokio::test]
        async fn a_fold_takes_one_action(
            #[values(false, true)] upper_first: bool,
            #[values([1, 2], [2, 1])] actions: [i32; 2],
        ) {
            leaves_the_same_rows(async |db| {
                fold_two_actions(db, upper_first, actions).await;
            })
            .await;
        }

        /// A move and a fold of items that have rows in all the tables a re-key
        /// writes.
        #[tokio::test]
        async fn a_move_and_a_fold() {
            leaves_the_same_rows(async |db| {
                let [from, to, loser, kept] = [0xE1, 0xE2, 0xF1, 0xF2].map(Uuid::from_u128);
                for (mark, item) in (1..).zip([from, to, loser, kept]) {
                    fill(db, item, mark).await;
                }
                let mut tx = db.writer().begin_write().await.expect("begin");
                move_item_rows(&mut tx, from, to, true).await.expect("move");
                fold_item_rows(&mut tx, loser, kept, true)
                    .await
                    .expect("fold");
                tx.commit().await.expect("commit");
            })
            .await;
        }

        /// Rows of `item`: some as the store writes them, and in the upper-case
        /// spelling two segments, one of a mode that `item` has already, and the
        /// rows of `raw_rows`.
        async fn fill(db: &Database, item: Uuid, mark: i32) {
            use AnalysisMode::{Commercial, Credits, Introduction, Preview, Recap};
            let store = FerrofinIntroSkipperStore::new(db.clone());
            let number = item.as_u128();
            let at = f64::from(mark);
            for segment in [
                seg(number, Introduction, at, at + 30.0, mark % 2 == 0),
                seg(number, Credits, 1200.0 + at, 1300.0, false),
                seg(number, Recap, 100.0 + at, 120.0, false),
            ] {
                store.update_timestamp(segment).await.expect("segment");
            }
            // Journals the delete and leaves a tombstone.
            store
                .delete_timestamp(item, Recap, None)
                .await
                .expect("tombstone");
            store
                .mark_analyzed(Introduction, &[(item, Some(i64::from(mark)))], "c", "k")
                .await
                .expect("record");
            store
                .mark_analyzed(Preview, &[(item, None)], "c", "k")
                .await
                .expect("record");
            store
                .set_excluded(Uuid::from_u128(0x5E), item, true)
                .await
                .expect("exclusion");
            store
                .record_settled(item, &[Introduction], &[item, Uuid::from_u128(0xAA)])
                .await
                .expect("list");
            store
                .set_preview_recommendation(item, true)
                .await
                .expect("overrides");
            let (_, upper) = spellings(item);
            for mode in [Introduction, Commercial] {
                sql::query(
                    r#"INSERT INTO "FerrofinIntroSkipperSegments" ("ItemId", "Type", "Start", "End")
                       VALUES (?1, ?2, ?3, 500)"#,
                )
                .bind(&upper)
                .bind(mode.value())
                .bind(at)
                .execute(db.writer())
                .await
                .expect("segment");
            }
            raw_rows(db, &upper, mark).await;
        }

        #[tokio::test]
        async fn a_reset_deletes_by_mode() {
            use AnalysisMode::{Commercial, Credits, Introduction, Preview, Recap};
            leaves_the_same_rows(async |db| {
                let store = FerrofinIntroSkipperStore::new(db.clone());
                let modes = [Introduction, Credits, Recap, Preview, Commercial];
                for (item, user) in [(1, false), (2, true), (3, false)] {
                    for (start, mode) in (0..).step_by(100).zip(modes) {
                        let start = f64::from(start);
                        let found = seg(item, mode, start, start + 30.0, user && mode == Credits);
                        store.update_timestamp(found).await.expect("segment");
                    }
                    for mode in modes {
                        store
                            .mark_analyzed(mode, &[(Uuid::from_u128(item), Some(9))], "h", "k")
                            .await
                            .expect("record");
                    }
                }
                store
                    .reset_items(
                        &[Uuid::from_u128(1), Uuid::from_u128(2)],
                        &[Introduction, Credits, Commercial],
                        (&[Introduction], &[Commercial]),
                    )
                    .await
                    .expect("reset");
            })
            .await;
        }

        #[tokio::test]
        async fn file_versions_are_numbers() {
            use AnalysisMode::{Credits, Introduction};
            leaves_the_same_rows(async |db| {
                let store = FerrofinIntroSkipperStore::new(db.clone());
                let [a, b, c] = [1, 2, 0xC].map(Uuid::from_u128);
                store
                    .mark_analyzed(
                        Introduction,
                        &[(a, Some(i64::MAX)), (b, None), (c, Some(-7)), (b, None)],
                        "h",
                        "k",
                    )
                    .await
                    .expect("records");
                store
                    .mark_analyzed(Credits, &[(c, None), (a, Some(1)), (a, Some(2))], "h", "k")
                    .await
                    .expect("records");
                store
                    .backfill_file_versions(&HashMap::from([(b, i64::MIN), (c, 10), (a, 11)]))
                    .await
                    .expect("backfill");
            })
            .await;
        }

        /// Ids of one and of two digits, and one that is another item's.
        #[tokio::test]
        async fn a_publish_retires_the_deletes_it_read() {
            leaves_the_same_rows(async |db| {
                let store = FerrofinIntroSkipperStore::new(db.clone());
                let item = Uuid::from_u128(0xA);
                for n in 1..=12 {
                    let owner = if n == 11 { Uuid::from_u128(0xB) } else { item };
                    sql::query(
                        r#"INSERT INTO "FerrofinIntroSkipperProjectionOperations"
                               ("ItemId", "SegmentId", "Type", "StartTicks", "EndTicks")
                           VALUES (?1, 's', 1, ?2, 100)"#,
                    )
                    .bind(owner.to_string())
                    .bind(n)
                    .execute(db.writer())
                    .await
                    .expect("operation");
                }
                store
                    .complete_projection(item, 1, &[1, 2, 11, 12])
                    .await
                    .expect("complete");
            })
            .await;
        }

        /// The marker is written, and written over another value; a season's own
        /// choice stays.
        #[tokio::test]
        async fn the_preview_setting_is_migrated_once() {
            leaves_the_same_rows(async |db| {
                let store = FerrofinIntroSkipperStore::new(db.clone());
                let [chosen, unset, new] = [0xA, 0xB, 0xC].map(Uuid::from_u128);
                let off = SeasonOverrides {
                    preview_from_credits_end: Some(false),
                    ..SeasonOverrides::default()
                };
                store
                    .set_analysis_overrides(chosen, &off)
                    .await
                    .expect("override");
                store
                    .set_preview_recommendation(unset, true)
                    .await
                    .expect("recommendation");
                for value in [None, Some("2")] {
                    if let Some(value) = value {
                        db.meta_set(PREVIEW_SETTING_MIGRATED, value)
                            .await
                            .expect("marker");
                    }
                    store
                        .complete_preview_setting_migration(&[chosen, unset, new, new])
                        .await
                        .expect("migrate");
                }
            })
            .await;
        }
    }
}
