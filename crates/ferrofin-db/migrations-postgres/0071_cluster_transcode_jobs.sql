-- expand: add the HA cluster's transcode job ownership.
--
-- 0071: the SQLite migration of this number says what the table is for.
CREATE TABLE "FerrofinTranscodeJobs" (
    "OutputId" TEXT COLLATE "C" PRIMARY KEY,
    "PlaySessionId" TEXT COLLATE "C",
    "DeviceId" TEXT COLLATE "C",
    "UserId" TEXT COLLATE "C",
    "OwnerInstanceId" TEXT COLLATE "C",
    "FencingToken" BIGINT NOT NULL DEFAULT 0,
    "State" TEXT COLLATE "C" NOT NULL,
    "LeaseExpiresAtMs" BIGINT NOT NULL,
    "HeartbeatAtMs" BIGINT NOT NULL,
    "StartedAtMs" BIGINT NOT NULL,
    "LastSegmentAtMs" BIGINT,
    "CompletedSegment" BIGINT NOT NULL DEFAULT -1,
    "StagingDir" TEXT COLLATE "C" NOT NULL,
    "PlaylistPath" TEXT COLLATE "C" NOT NULL,
    "ArgsHash" TEXT COLLATE "C",
    "SupersededBy" TEXT COLLATE "C",
    "Error" TEXT COLLATE "C"
);
CREATE INDEX "FerrofinIX_TranscodeJobs_PlaySession"
    ON "FerrofinTranscodeJobs" ("PlaySessionId" NULLS FIRST);
CREATE INDEX "FerrofinIX_TranscodeJobs_LeaseExpiresAt"
    ON "FerrofinTranscodeJobs" ("LeaseExpiresAtMs" NULLS FIRST);
CREATE INDEX "FerrofinIX_TranscodeJobs_Owner"
    ON "FerrofinTranscodeJobs" ("OwnerInstanceId" NULLS FIRST);
