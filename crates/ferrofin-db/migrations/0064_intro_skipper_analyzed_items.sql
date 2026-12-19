-- 0064: add FerrofinIntroSkipperAnalyzedItems, Intro Skipper 12.0's per-episode analysis record, filled from each season state's analysed lists, hashes and file versions.
--
-- Port of intro-skipper 12.0's `AnalyzedItems` (`DbAnalyzedItem`, `AnalysisRecord`): one record per
-- item and mode (`Type`, the plugin's `AnalysisMode`) says the item was analysed for the mode, with or
-- without a result, under `ConfigHash`, at `FileVersion` (the media file's version, or while the mode
-- detected from subtitles its sidecars'; NULL makes no claim) and with `KeepHash` (NULL before a pass
-- writes or confirms one). Ferrofin kept these per season (`FerrofinIntroSkipperSeasonStates`, 0038,
-- 0059, 0062, 0063); a pass now judges, records and resets each episode by its own record, so a
-- result a pass keeps keeps the hash it was found with. `ItemId` is the store's lowercase GUID; the
-- table is keyed by its primary key alone (`WITHOUT ROWID`), about 120 bytes a record.
--
-- Every episode a season state lists for a mode becomes a record under the state's hashes and the
-- version recorded for it, so nothing is analysed again for the move. A list or version map that is
-- not JSON reads as empty, an element that is not a GUID is skipped and a version that is not an
-- integer reads as none, as Ferrofin read them; an
-- episode two season states list for one mode keeps the record of the state stored first.
--
-- Additive, for the previous version running beside this one: it never reads the new table, and the
-- season states keep the lists, hashes and versions it reads and writes, which this version no
-- longer touches. So what it writes during the overlap stays out of the records: an episode it
-- analyses has no record here, and is analysed again once, and an edit or erase it makes leaves the
-- records it would have cleared, which stand until the episode is analysed again for another reason.
CREATE TABLE "FerrofinIntroSkipperAnalyzedItems" (
    "ItemId" TEXT NOT NULL,
    "Type" INTEGER NOT NULL,
    "ConfigHash" TEXT NOT NULL,
    "FileVersion" INTEGER,
    "KeepHash" TEXT,
    PRIMARY KEY ("ItemId", "Type")
) WITHOUT ROWID;

INSERT OR IGNORE INTO "FerrofinIntroSkipperAnalyzedItems"
    ("ItemId", "Type", "ConfigHash", "FileVersion", "KeepHash")
SELECT lower(e.value), s."Type", s."ConfigHash",
       coalesce(
           CASE WHEN json_valid(s."SubtitleFileVersions") THEN
               CASE WHEN json_type(s."SubtitleFileVersions", '$."' || lower(e.value) || '"') = 'integer'
                    THEN json_extract(s."SubtitleFileVersions", '$."' || lower(e.value) || '"') END END,
           CASE WHEN json_valid(s."FileVersions") THEN
               CASE WHEN json_type(s."FileVersions", '$."' || lower(e.value) || '"') = 'integer'
                    THEN json_extract(s."FileVersions", '$."' || lower(e.value) || '"') END END),
       s."KeepHash"
FROM "FerrofinIntroSkipperSeasonStates" AS s,
     json_each(coalesce(CASE WHEN json_valid(s."EpisodeIds") THEN
                            CASE WHEN json_type(s."EpisodeIds") = 'array' THEN s."EpisodeIds" END END,
                        '[]')) AS e
WHERE e.type = 'text' AND length(e.value) = 36 AND e.value NOT GLOB '*[^0-9A-Fa-f-]*'
  AND substr(e.value, 9, 1) = '-' AND substr(e.value, 14, 1) = '-'
  AND substr(e.value, 19, 1) = '-' AND substr(e.value, 24, 1) = '-'
  AND length(replace(e.value, '-', '')) = 32
  AND s."ConfigHash" <> ''
ORDER BY s.rowid, e.key;
