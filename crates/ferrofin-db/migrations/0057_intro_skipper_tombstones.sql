-- 0057: add the Intro Skipper's segment provenance ("Source") and FerrofinIntroSkipperTombstones, the automatic segments a user deleted.
--
-- Port of intro-skipper 12.0's segment store (`1390a29`): every segment records where it came
-- from (`DbSegment.Source`, the plugin's `SegmentSource`: Unknown 0, Chapter 1, Chromaprint 2,
-- BlackFrame 3, CreditsDerived 4, User 5, Combined 6, KeyframeVisuals 7, Subtitle 8), and
-- deleting an automatic segment keeps it as a tombstone (12.0's `Suppressed` rows) that stops
-- analysis from storing that range again until an erase removes it.
--
-- Additive, for the previous version running beside this one: it never names "Source", so its
-- inserts take 0 (Unknown), and "IsUserProvided" stays the column that says a user entered a
-- segment; it never reads the tombstone table, so it sees a deleted segment as gone, as it
-- deleted segments itself. A range it detects again while both run is stored, as before.
--
-- A tombstone keeps the deleted row's "Id" (the segment table's AUTOINCREMENT never hands it
-- out again) and its columns; "ItemId" is the lowercase hyphenated GUID the segment table uses,
-- "Type" the plugin's `AnalysisMode`, "Start"/"End" seconds.
ALTER TABLE "FerrofinIntroSkipperSegments" ADD COLUMN "Source" INTEGER NOT NULL DEFAULT 0;

CREATE TABLE "FerrofinIntroSkipperTombstones" (
    "Id" INTEGER PRIMARY KEY,
    "ItemId" TEXT NOT NULL,
    "Type" INTEGER NOT NULL,
    "Start" REAL NOT NULL,
    "End" REAL NOT NULL,
    "Source" INTEGER NOT NULL DEFAULT 0,
    "ConfigHash" TEXT NOT NULL DEFAULT ''
);
CREATE INDEX "FerrofinIX_IntroSkipperTombstones_ItemId_Type"
    ON "FerrofinIntroSkipperTombstones" ("ItemId", "Type");
