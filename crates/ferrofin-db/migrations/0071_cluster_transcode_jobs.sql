-- expand: add the HA cluster's transcode job ownership.
--
-- The HA design (docs/investigations/postgres-ha-state-design.md, section
-- 4.10) moves the state a second replica needs out of process memory:
-- FerrofinTranscodeJobs is which pod owns a transcode output, with its lease,
-- fence, heartbeat and handoff cursor. A pod reads and writes it instead of
-- its own registry when the backend is PostgreSQL; on SQLite it exists and
-- stays empty, so one migration chain still serves both backends (I7).
--
-- Times are INTEGER milliseconds since the Unix epoch, always written from the
-- database clock, never from a process clock (I2).
--
-- Purely additive: the table starts empty, nothing is backfilled, and the
-- previous version never reads or writes it.
CREATE TABLE "FerrofinTranscodeJobs" (
    "OutputId" TEXT NOT NULL PRIMARY KEY,
    "PlaySessionId" TEXT NULL,
    "DeviceId" TEXT NULL,
    "UserId" TEXT NULL,
    "OwnerInstanceId" TEXT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "State" TEXT NOT NULL,
    "LeaseExpiresAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "StartedAtMs" INTEGER NOT NULL,
    "LastSegmentAtMs" INTEGER NULL,
    "CompletedSegment" INTEGER NOT NULL DEFAULT -1,
    "StagingDir" TEXT NOT NULL,
    "PlaylistPath" TEXT NOT NULL,
    "ArgsHash" TEXT NULL,
    "SupersededBy" TEXT NULL,
    "Error" TEXT NULL
);
CREATE INDEX "FerrofinIX_TranscodeJobs_PlaySession"
    ON "FerrofinTranscodeJobs" ("PlaySessionId");
CREATE INDEX "FerrofinIX_TranscodeJobs_LeaseExpiresAt"
    ON "FerrofinTranscodeJobs" ("LeaseExpiresAtMs");
CREATE INDEX "FerrofinIX_TranscodeJobs_Owner"
    ON "FerrofinTranscodeJobs" ("OwnerInstanceId");
