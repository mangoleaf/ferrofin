-- 0061: add Intro Skipper's projection journal, FerrofinIntroSkipperProjectionQueue and FerrofinIntroSkipperProjectionOperations.
--
-- Port of intro-skipper 12.0's `AddSegmentProjectionJournal` (`e29a760`): the work of publishing
-- the plugin's segments into MediaSegments, kept until it is done, so a change made while
-- publishing is off, or whose publish failed, or that a restart interrupted, is published later
-- and once. A queue row marks an item whose published segments are behind its stored ones
-- ("Version" grows with each change, so a publish retires only the work it read; "AttemptCount",
-- "NextAttemptAt" and "Failure" record failed attempts and when to try again). An operation row
-- is the delete of one published segment, applied only while that row still has the recorded
-- "Type" and bounds: another provider's segment deleted in the segment editor, and the plugin's
-- own segment deleted while its publish waits, which also answers a repeat of that delete.
--
-- Additive, for the previous version running beside this one: it never reads or writes these
-- tables, and publishes its own changes at once as before. A change it makes is not journaled,
-- so this version publishes it at the item's next change or refresh, as the previous one did.
--
-- "ItemId" and "SegmentId" are lowercase hyphenated GUIDs (the store's convention), "Type" a
-- MediaSegmentType (Unknown 0, Commercial 1, Preview 2, Recap 3, Outro 4, Intro 5), the bounds
-- ticks, "NextAttemptAt" Unix milliseconds (NULL: due now).
CREATE TABLE "FerrofinIntroSkipperProjectionQueue" (
    "ItemId" TEXT NOT NULL PRIMARY KEY,
    "Version" INTEGER NOT NULL,
    "AttemptCount" INTEGER NOT NULL DEFAULT 0,
    "NextAttemptAt" INTEGER,
    "Failure" TEXT
);
CREATE INDEX "FerrofinIX_IntroSkipperProjectionQueue_NextAttemptAt"
    ON "FerrofinIntroSkipperProjectionQueue" ("NextAttemptAt");

CREATE TABLE "FerrofinIntroSkipperProjectionOperations" (
    "Id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "ItemId" TEXT NOT NULL,
    "SegmentId" TEXT NOT NULL,
    "Type" INTEGER NOT NULL,
    "StartTicks" INTEGER NOT NULL,
    "EndTicks" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_IntroSkipperProjectionOperations_ItemId"
    ON "FerrofinIntroSkipperProjectionOperations" ("ItemId");
