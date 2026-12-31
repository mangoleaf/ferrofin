-- expand: record cross-pod transcode consumer activity for idle reaping.
--
-- 0076: the SQLite migration of this number says what the table is for.
CREATE TABLE "FerrofinTranscodeActivity" (
    "OutputId" TEXT COLLATE "C" NOT NULL,
    "InstanceId" TEXT COLLATE "C" NOT NULL,
    "ActiveRequests" BIGINT NOT NULL DEFAULT 0,
    "LastActivityAtMs" BIGINT NOT NULL,
    PRIMARY KEY ("OutputId", "InstanceId")
);
