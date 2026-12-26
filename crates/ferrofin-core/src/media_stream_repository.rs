//! [`FerrofinMediaStreamRepository`] — the concrete [`MediaStreamRepository`] over
//! `ferrofin-db`.
//!
//! Port of `MediaStreamRepository`. Reads and writes the `MediaStreamInfos`
//! table (one row per stream on an item). In C# the repository maps between the
//! ~55-column entity and the domain `MediaStream`, expanding/reversing virtual
//! paths via `IServerApplicationHost` and localizing labels via
//! `ILocalizationManager`; both are DTO-layer concerns handled downstream, so the
//! trait here works directly on [`MediaStreamInfoEntity`] rows and neither
//! sibling manager is taken as a field.
//!
//! `SaveMediaStreams` in C# deletes then re-inserts the item's streams inside a
//! transaction; that replace-in-one-transaction shape is preserved. The
//! stored `StreamType` is an `INTEGER` discriminant, mapped from the wire
//! [`MediaStreamType`] via [`crate::db_error::media_stream_type_disc`].

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::MediaStreamInfoEntity;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::entities::MediaStreamType;
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::persistence::{MediaStreamQuery, MediaStreamRepository};

use crate::db_error::{db_err, media_stream_type_disc};

/// The DTO builder's `HasSubtitles`/`HasLyrics` probe: the subset of `ids` that
/// carry at least one stream of the bound type. `?1` is the stream-type
/// discriminant, `?2..` the item ids.
///
/// The table's primary key is `(ItemId, StreamIndex)`, so this *looks* like a
/// per-id seek — but it is not one off the PK. `StreamType = ?1` is an equality
/// on the leading column of `IX_MediaStreamInfos_StreamType`, and SQLite scores
/// that cheaper than the `IN` list: the plan it picks unaided SCANS every
/// subtitle stream row in the library, tests `ItemId IN (…)` per row, and
/// builds a temp b-tree for the `DISTINCT` — a cost that grows with library
/// size, on a statement that fires on every list page carrying videos.
/// `FerrofinIX_MediaStreamInfos_ItemId_StreamType` (migration 0016) gives the
/// planner a leading-`ItemId` alternative that also covers the projection, and
/// `subtitle_probe_uses_the_item_id_index` pins that it stays chosen.
fn stream_type_probe_sql(ids: usize) -> String {
    let ph = ferrofin_db::numbered_placeholders(2..=ids + 1);
    format!(
        r#"SELECT DISTINCT "ItemId" FROM "MediaStreamInfos"
                   WHERE "StreamType" = ?1 AND "ItemId" IN ({ph})"#
    )
}

/// The concrete media-stream repository.
#[derive(Clone)]
pub struct FerrofinMediaStreamRepository {
    db: Database,
    /// The virtual-path pair a stream's `Path` is stored and read with
    /// (`MediaStreamRepository.GetPathToSave` / `RestorePath`): the identity
    /// (unit tests) stores and reads it as given.
    virtual_paths: crate::virtual_paths::VirtualPathExpander,
}

impl std::fmt::Debug for FerrofinMediaStreamRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinMediaStreamRepository")
            .finish_non_exhaustive()
    }
}

impl FerrofinMediaStreamRepository {
    /// Creates a media-stream repository over the given database.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            db,
            virtual_paths: crate::virtual_paths::VirtualPathExpander::identity(),
        }
    }

    /// Wires the virtual-path tokens: a stream file in this server's data or
    /// metadata directory (a downloaded subtitle, a recording's sidecar) is
    /// stored as `%AppDataPath%/…` or `%MetadataPath%/…` and expanded on every
    /// read, as upstream's `MediaStreamRepository` does (`:69-87,209`).
    #[must_use]
    pub fn with_virtual_paths(
        mut self,
        virtual_paths: crate::virtual_paths::VirtualPathExpander,
    ) -> Self {
        self.virtual_paths = virtual_paths;
        self
    }

    /// `RestorePath`: the row's stored `Path` expanded to this server's
    /// directories.
    fn restore_path(&self, mut row: MediaStreamInfoEntity) -> MediaStreamInfoEntity {
        self.virtual_paths.expand_in_place(&mut row.path);
        row
    }

    /// The subset of `item_ids` carrying at least one stream of `stream_type`.
    ///
    /// Shared by the `HasSubtitles` and `HasLyrics` probes, which differ only in
    /// the discriminant they bind and both fire on every list page — one place
    /// to keep the chunking and the index-friendly statement.
    async fn item_ids_with_stream_type(
        &self,
        stream_type: MediaStreamType,
        item_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, ServiceError> {
        let mut matching = Vec::new();
        for chunk in ferrofin_db::padded_in_chunks(item_ids, self.db.backend().list_max()) {
            let sql = stream_type_probe_sql(chunk.len());
            let mut query = sql::query_scalar::<String>(sql::AssertSqlSafe(sql))
                .bind(i64::from(media_stream_type_disc(stream_type)));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for row in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let Ok(id) = Uuid::parse_str(&row) {
                    matching.push(id);
                }
            }
        }
        Ok(matching)
    }
}

/// The full ordered column list of `MediaStreamInfos`, shared by the insert
/// statement and its `VALUES` placeholder list so the two never drift.
const STREAM_COLUMNS: &str = r#"
    "ItemId", "StreamIndex", "AspectRatio", "AverageFrameRate", "BitDepth",
    "BitRate", "BlPresentFlag", "ChannelLayout", "Channels", "Codec", "CodecTag",
    "CodecTimeBase", "ColorPrimaries", "ColorSpace", "ColorTransfer", "Comment",
    "DvBlSignalCompatibilityId", "DvLevel", "DvProfile", "DvVersionMajor",
    "DvVersionMinor", "ElPresentFlag", "Hdr10PlusPresentFlag", "Height",
    "IsAnamorphic", "IsAvc", "IsDefault", "IsExternal", "IsForced",
    "IsHearingImpaired", "IsInterlaced", "IsOriginal", "KeyFrames", "Language",
    "Level", "NalLengthSize", "Path", "PixelFormat", "Profile", "RealFrameRate",
    "RefFrames", "Rotation", "RpuPresentFlag", "SampleRate", "StreamType",
    "TimeBase", "Title", "Width"
"#;

#[async_trait]
impl MediaStreamRepository for FerrofinMediaStreamRepository {
    async fn get_media_streams(
        &self,
        filter: &MediaStreamQuery,
    ) -> Result<Vec<MediaStreamInfoEntity>, ServiceError> {
        let mut sql = String::from(r#"SELECT * FROM "MediaStreamInfos" WHERE "ItemId" = ?"#);
        if filter.index.is_some() {
            sql.push_str(r#" AND "StreamIndex" = ?"#);
        }
        if filter.stream_type.is_some() {
            sql.push_str(r#" AND "StreamType" = ?"#);
        }
        sql.push_str(r#" ORDER BY "StreamIndex""#);

        let mut query = sql::query_as::<MediaStreamInfoEntity>(sql::AssertSqlSafe(sql))
            .bind(guid_to_db(filter.item_id));
        if let Some(index) = filter.index {
            query = query.bind(i64::from(index));
        }
        if let Some(stream_type) = filter.stream_type {
            query = query.bind(i64::from(media_stream_type_disc(stream_type)));
        }
        Ok(query
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|row| self.restore_path(row))
            .collect())
    }

    async fn get_media_streams_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<MediaStreamInfoEntity>>, ServiceError> {
        let mut map: std::collections::HashMap<Uuid, Vec<MediaStreamInfoEntity>> =
            std::collections::HashMap::with_capacity(item_ids.len());
        if item_ids.is_empty() {
            return Ok(map);
        }
        // One query for the whole page; rows arrive in per-item StreamIndex order.
        for chunk in ferrofin_db::padded_in_chunks(item_ids, self.db.backend().list_max()) {
            let ph = ferrofin_db::numbered_placeholders(1..=chunk.len());
            let sql = format!(
                r#"SELECT * FROM "MediaStreamInfos" WHERE "ItemId" IN ({ph})
                   ORDER BY "ItemId", "StreamIndex""#,
            );
            let mut query = sql::query_as::<MediaStreamInfoEntity>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for row in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let Ok(id) = Uuid::parse_str(&row.item_id) {
                    map.entry(id).or_default().push(self.restore_path(row));
                }
            }
        }
        Ok(map)
    }

    async fn sync_has_subtitles(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let id = guid_to_db(item_id);
        // The JSON functions read `Data` only once `json_valid` passed: they
        // raise on malformed input, which would fail the statement. The value
        // is compared by its JSON type, as a boolean is a number to SQLite's
        // `json_extract` and a text to PostgreSQL's. So a stored 0 or 1, which
        // nothing here writes, does not agree and becomes a boolean.
        let written = sql::query(
            r#"UPDATE "BaseItems"
               SET "Data" = json_set(coalesce(nullif("Data", ''), '{}'), '$.HasSubtitles',
                   json(CASE WHEN EXISTS (SELECT 1 FROM "MediaStreamInfos"
                                          WHERE "ItemId" = ?1 AND "StreamType" = ?2)
                        THEN 'true' ELSE 'false' END))
               WHERE "Id" = ?1
                 AND CASE WHEN json_valid(coalesce(nullif("Data", ''), '{}'))
                     THEN json_type(coalesce(nullif("Data", ''), '{}')) = 'object'
                          AND json_type(coalesce(nullif("Data", ''), '{}'), '$.HasSubtitles')
                              IS NOT CASE WHEN EXISTS (SELECT 1 FROM "MediaStreamInfos"
                                                       WHERE "ItemId" = ?1 AND "StreamType" = ?2)
                                     THEN 'true' ELSE 'false' END
                     ELSE 0 END"#,
        )
        .bind(&id)
        .bind(i64::from(media_stream_type_disc(MediaStreamType::Subtitle)))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?
        .rows_affected();
        if written > 0 {
            self.db.note_items_written([id.as_str()]);
        }
        Ok(())
    }

    async fn get_item_ids_with_subtitles(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, ServiceError> {
        // Ids-only page query for the DTO builder's `HasSubtitles` — no stream
        // rows materialize. See [`stream_type_probe_sql`] for why the index it
        // resolves off is `FerrofinIX_MediaStreamInfos_ItemId_StreamType` and
        // not the table's primary key.
        self.item_ids_with_stream_type(MediaStreamType::Subtitle, item_ids)
            .await
    }

    async fn get_item_ids_with_lyrics(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        // Same ids-only shape as the subtitle probe, off the same index — the
        // DTO builder needs `HasLyrics` on every Audio row and must not
        // materialize stream rows to get it.
        self.item_ids_with_stream_type(MediaStreamType::Lyric, item_ids)
            .await
    }

    async fn get_media_stream_languages(
        &self,
        stream_type: MediaStreamType,
    ) -> Result<Vec<String>, ServiceError> {
        // Distinct language codes for streams of this type across the library,
        // "und" (undetermined) standing in for a missing/empty language (C#).
        let rows = sql::query_scalar::<String>(
            r#"SELECT DISTINCT CASE WHEN "Language" IS NULL OR "Language" = ''
                 THEN 'und' ELSE "Language" END
               FROM "MediaStreamInfos" WHERE "StreamType" = ?1"#,
        )
        .bind(i64::from(media_stream_type_disc(stream_type)))
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows)
    }

    async fn save_media_streams(
        &self,
        item_id: Uuid,
        streams: &[MediaStreamInfoEntity],
    ) -> Result<(), ServiceError> {
        let item_id_db = guid_to_db(item_id);
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(r#"DELETE FROM "MediaStreamInfos" WHERE "ItemId" = ?1"#)
            .bind(&item_id_db)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        // Many rows per statement (gl-1181): a scan saves every item's
        // streams, one awaited statement per stream otherwise.
        let columns = STREAM_COLUMNS.split(',').count();
        for chunk in
            ferrofin_db::power_of_two_chunks(streams, ferrofin_db::BATCH_BIND_CHUNK / columns)
        {
            let sql = format!(
                r#"INSERT INTO "MediaStreamInfos" ({STREAM_COLUMNS}) VALUES {}"#,
                ferrofin_db::values_rows(chunk.len(), columns)
            );
            let mut query = sql::query(sql::AssertSqlSafe(sql));
            for s in chunk {
                query = query
                    .bind(&item_id_db)
                    .bind(s.stream_index)
                    .bind(&s.aspect_ratio)
                    .bind(s.average_frame_rate)
                    .bind(s.bit_depth)
                    .bind(s.bit_rate)
                    .bind(s.bl_present_flag)
                    .bind(&s.channel_layout)
                    .bind(s.channels)
                    .bind(&s.codec)
                    .bind(&s.codec_tag)
                    .bind(&s.codec_time_base)
                    .bind(&s.color_primaries)
                    .bind(&s.color_space)
                    .bind(&s.color_transfer)
                    .bind(&s.comment)
                    .bind(s.dv_bl_signal_compatibility_id)
                    .bind(s.dv_level)
                    .bind(s.dv_profile)
                    .bind(s.dv_version_major)
                    .bind(s.dv_version_minor)
                    .bind(s.el_present_flag)
                    .bind(s.hdr10_plus_present_flag)
                    .bind(s.height)
                    .bind(s.is_anamorphic)
                    .bind(s.is_avc)
                    .bind(s.is_default)
                    .bind(s.is_external)
                    .bind(s.is_forced)
                    .bind(s.is_hearing_impaired)
                    .bind(s.is_interlaced)
                    .bind(s.is_original)
                    .bind(&s.key_frames)
                    .bind(&s.language)
                    .bind(s.level)
                    .bind(&s.nal_length_size)
                    .bind(
                        s.path
                            .as_deref()
                            .map(|path| self.virtual_paths.reverse(path)),
                    )
                    .bind(&s.pixel_format)
                    .bind(&s.profile)
                    .bind(s.real_frame_rate)
                    .bind(s.ref_frames)
                    .bind(s.rotation)
                    .bind(s.rpu_present_flag)
                    .bind(s.sample_rate)
                    .bind(s.stream_type)
                    .bind(&s.time_base)
                    .bind(&s.title)
                    .bind(s.width);
            }
            query.execute(&mut *tx).await.map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::FerrofinMediaStreamRepository;
    use crate::test_support::{seed_item, test_db};
    use ferrofin_db::entities::base_items::MediaStreamInfoEntity;
    use ferrofin_db::sql;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::MediaStreamType;
    use ferrofin_traits::persistence::{MediaStreamQuery, MediaStreamRepository};
    use uuid::Uuid;

    /// `sync_has_subtitles` stores `Data.HasSubtitles` from the item's rows in
    /// one statement: a `NULL` or empty blob becomes an object holding it, a
    /// missing, `null` or disagreeing key is written, one that holds a text or a
    /// number among them, and an agreeing boolean or a blob that is no JSON
    /// object is left as it was, byte for byte.
    #[rstest::rstest]
    #[case::null(None, true, Some(r#"{"HasSubtitles":true}"#))]
    #[case::empty(Some(""), false, Some(r#"{"HasSubtitles":false}"#))]
    #[case::missing(Some(r#"{"A":1}"#), false, Some(r#"{"A":1,"HasSubtitles":false}"#))]
    #[case::null_value(
        Some(r#"{"HasSubtitles":null}"#),
        true,
        Some(r#"{"HasSubtitles":true}"#)
    )]
    #[case::disagrees(
        Some(r#"{"HasSubtitles":true,"A":1}"#),
        false,
        Some(r#"{"HasSubtitles":false,"A":1}"#)
    )]
    #[case::agrees(
        Some(r#"{"HasSubtitles": true, "A" : 1}"#),
        true,
        Some(r#"{"HasSubtitles": true, "A" : 1}"#)
    )]
    #[case::text(
        Some(r#"{"HasSubtitles":"true"}"#),
        true,
        Some(r#"{"HasSubtitles":true}"#)
    )]
    #[case::text_true_without_a_row(
        Some(r#"{"HasSubtitles":"true"}"#),
        false,
        Some(r#"{"HasSubtitles":false}"#)
    )]
    #[case::number(Some(r#"{"HasSubtitles":1}"#), true, Some(r#"{"HasSubtitles":true}"#))]
    #[case::number_without_a_row(
        Some(r#"{"HasSubtitles":0}"#),
        false,
        Some(r#"{"HasSubtitles":false}"#)
    )]
    #[case::invalid(Some("not json"), true, Some("not json"))]
    #[case::array(Some("[1]"), true, Some("[1]"))]
    #[tokio::test]
    async fn sync_has_subtitles_stores_the_flag_the_rows_hold(
        #[case] data: Option<&str>,
        #[case] subtitle: bool,
        #[case] expected: Option<&str>,
    ) {
        let db = test_db().await;
        let id = Uuid::new_v4();
        seed_item(&db, id, BaseItemKind::Movie).await;
        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
            .bind(ferrofin_db::store::guid_to_db(id))
            .bind(data)
            .execute(db.writer())
            .await
            .expect("seed data");
        let repo = FerrofinMediaStreamRepository::new(db.clone());
        let mut rows = vec![stream(0, 1, None)];
        if subtitle {
            rows.push(stream(1, 2, Some("eng")));
        }
        repo.save_media_streams(id, &rows).await.expect("rows");

        repo.sync_has_subtitles(id).await.expect("sync");

        let stored: Option<String> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("data");
        assert_eq!(stored.as_deref(), expected);
    }

    /// No row, nothing to write, and no error.
    #[tokio::test]
    async fn sync_has_subtitles_without_a_row_writes_nothing() {
        FerrofinMediaStreamRepository::new(test_db().await)
            .sync_has_subtitles(Uuid::new_v4())
            .await
            .expect("sync");
    }

    fn stream(index: i64, stream_type: i32, language: Option<&str>) -> MediaStreamInfoEntity {
        MediaStreamInfoEntity {
            item_id: String::new(),
            stream_index: index,
            aspect_ratio: None,
            average_frame_rate: None,
            bit_depth: None,
            bit_rate: None,
            bl_present_flag: None,
            channel_layout: None,
            channels: None,
            codec: Some("h264".to_owned()),
            codec_tag: None,
            codec_time_base: None,
            color_primaries: None,
            color_space: None,
            color_transfer: None,
            comment: None,
            dv_bl_signal_compatibility_id: None,
            dv_level: None,
            dv_profile: None,
            dv_version_major: None,
            dv_version_minor: None,
            el_present_flag: None,
            hdr10_plus_present_flag: None,
            height: None,
            is_anamorphic: None,
            is_avc: None,
            is_default: false,
            is_external: false,
            is_forced: false,
            is_hearing_impaired: None,
            is_interlaced: None,
            is_original: false,
            key_frames: None,
            language: language.map(str::to_owned),
            level: None,
            nal_length_size: None,
            path: None,
            pixel_format: None,
            profile: None,
            real_frame_rate: None,
            ref_frames: None,
            rotation: None,
            rpu_present_flag: None,
            sample_rate: None,
            stream_type,
            time_base: None,
            title: None,
            width: None,
        }
    }

    /// gl-1581: a stream file in the metadata directory (a downloaded
    /// subtitle) is stored `%MetadataPath%/…`, as upstream's
    /// `MediaStreamRepository` writes it (`GetPathToSave`), and every read
    /// gives the resolved path back (`RestorePath`), the batch read included.
    #[tokio::test]
    async fn a_stream_path_is_stored_tokenised_and_read_back_resolved() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let root = tempfile::tempdir().expect("tempdir");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let repo = FerrofinMediaStreamRepository::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(std::sync::Arc::clone(&paths)),
        );
        let resolved = format!("{metadata}/library/ab/abcd/movie.en.srt");
        let mut subtitle = stream(0, 2, Some("eng"));
        subtitle.path = Some(resolved.clone());
        repo.save_media_streams(item, std::slice::from_ref(&subtitle))
            .await
            .expect("save");

        let stored: Option<String> =
            sql::query_scalar(r#"SELECT "Path" FROM "MediaStreamInfos" WHERE "ItemId" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(item))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(
            stored.as_deref(),
            Some("%MetadataPath%/library/ab/abcd/movie.en.srt")
        );
        let one = repo
            .get_media_streams(&MediaStreamQuery {
                item_id: item,
                stream_type: None,
                index: None,
            })
            .await
            .expect("read");
        assert_eq!(one[0].path.as_deref(), Some(resolved.as_str()));
        let batch = repo.get_media_streams_batch(&[item]).await.expect("batch");
        assert_eq!(batch[&item][0].path.as_deref(), Some(resolved.as_str()));
    }

    /// More streams than one statement's rows are saved whole, each with its
    /// own values (gl-1181).
    #[tokio::test]
    async fn many_streams_are_saved_whole_and_in_order() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let repo = FerrofinMediaStreamRepository::new(db);
        let languages: Vec<String> = Vec::from_fn(25, |i| format!("l{i:02}"));
        let streams: Vec<MediaStreamInfoEntity> = Vec::from_fn(25, |i| {
            stream(i64::try_from(i).expect("index"), 2, Some(&languages[i]))
        });
        repo.save_media_streams(item, &streams).await.expect("save");
        let got: Vec<(i64, Option<String>)> = repo
            .get_media_streams(&MediaStreamQuery {
                item_id: item,
                stream_type: None,
                index: None,
            })
            .await
            .expect("all")
            .into_iter()
            .map(|s| (s.stream_index, s.language))
            .collect();
        let expected: Vec<(i64, Option<String>)> =
            (0..25).zip(languages.into_iter().map(Some)).collect();
        assert_eq!(got, expected);
    }

    /// Two streams of one index are refused, and the stored ones stay.
    #[tokio::test]
    async fn a_failed_save_keeps_the_stored_streams() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let repo = FerrofinMediaStreamRepository::new(db);
        repo.save_media_streams(item, &[stream(0, 1, Some("eng"))])
            .await
            .expect("save");

        repo.save_media_streams(item, &[stream(1, 0, None), stream(1, 0, None)])
            .await
            .expect_err("one index twice");

        let kept = repo
            .get_media_streams(&MediaStreamQuery {
                item_id: item,
                stream_type: None,
                index: None,
            })
            .await
            .expect("read");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].language.as_deref(), Some("eng"));
    }

    #[tokio::test]
    async fn save_filter_and_languages() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let repo = FerrofinMediaStreamRepository::new(db);

        // index 0 = video, index 1 = audio (eng), index 2 = subtitle (no lang).
        repo.save_media_streams(
            item,
            &[
                stream(0, 1, None),
                stream(1, 0, Some("eng")),
                stream(2, 2, None),
            ],
        )
        .await
        .expect("save");

        let all = repo
            .get_media_streams(&MediaStreamQuery {
                item_id: item,
                stream_type: None,
                index: None,
            })
            .await
            .expect("all");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].stream_index, 0);

        let audio = repo
            .get_media_streams(&MediaStreamQuery {
                item_id: item,
                stream_type: Some(MediaStreamType::Audio),
                index: None,
            })
            .await
            .expect("audio");
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].language.as_deref(), Some("eng"));

        let sub_langs = repo
            .get_media_stream_languages(MediaStreamType::Subtitle)
            .await
            .expect("langs");
        assert_eq!(sub_langs, vec!["und".to_owned()]);
    }

    /// A probe that saw `disposition.original = 1` lands as `IsOriginal = 1`
    /// on the row (12.0's `NOT NULL DEFAULT 0` column) and reads back `true`;
    /// the model → entity conversion the scan uses carries it across.
    #[tokio::test]
    async fn is_original_round_trips_through_the_row() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let repo = FerrofinMediaStreamRepository::new(db.clone());

        let probed = ferrofin_model::entities_media::MediaStream {
            index: 1,
            stream_type: MediaStreamType::Audio,
            is_original: true,
            ..Default::default()
        };
        let original = crate::media_source_manager::stream_dto_to_entity(
            &ferrofin_db::store::guid_to_db(item),
            &probed,
        );
        assert!(original.is_original);
        repo.save_media_streams(item, &[stream(0, 1, None), original])
            .await
            .expect("save");

        let rows = repo
            .get_media_streams(&MediaStreamQuery {
                item_id: item,
                stream_type: None,
                index: None,
            })
            .await
            .expect("rows");
        assert_eq!(
            rows.iter().map(|s| s.is_original).collect::<Vec<_>>(),
            [false, true]
        );
        let stored: Vec<bool> = sql::query_scalar(
            r#"SELECT "IsOriginal" FROM "MediaStreamInfos" WHERE "ItemId" = ?1 ORDER BY "StreamIndex""#,
        )
        .bind(ferrofin_db::store::guid_to_db(item))
        .fetch_all(db.pool())
        .await
        .expect("column");
        assert_eq!(stored, [false, true]);
        // And back into the DTO the playback path builds from the row.
        assert!(crate::media_source_manager::stream_to_dto(rows[1].clone()).is_original);
    }

    /// The `HasSubtitles` probe must seek by `ItemId`, never scan the library's
    /// subtitle streams by `StreamType`. Without
    /// `FerrofinIX_MediaStreamInfos_ItemId_StreamType` SQLite picks
    /// `IX_MediaStreamInfos_StreamType` and walks every subtitle row (4,169 of
    /// 9,368 on the bench library) plus a temp b-tree for the `DISTINCT`:
    /// 710 µs vs 33 µs for a 50-id page, on a statement that fires on every
    /// list page carrying videos. Pinned here against the real migrated schema,
    /// at every length a padded list takes: the planner weighs the `IN` list's
    /// length against the `StreamType` equality (gl-1243).
    #[tokio::test]
    async fn subtitle_probe_uses_the_item_id_index() {
        let db = test_db().await;
        for n in (1..=ferrofin_db::PADDED_LIST_MAX.ilog2()).map(|k| 1_usize << k) {
            let sql = super::stream_type_probe_sql(n);
            let explain = format!("EXPLAIN QUERY PLAN {sql}");
            let mut query = sql::query_as::<(i64, i64, i64, String)>(sql::AssertSqlSafe(explain));
            for _ in 0..=n {
                query = query.bind("x");
            }
            let plan: Vec<String> = query
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .into_iter()
                .map(|(_, _, _, detail)| detail)
                .collect();

            assert!(
                plan.iter().any(|s| s.contains("ItemId=?")),
                "{n} ids: subtitle probe must seek by ItemId, got: {plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.contains("TEMP B-TREE")),
                "{n} ids: subtitle probe must not sort for DISTINCT, got: {plan:?}"
            );
        }
    }
}
