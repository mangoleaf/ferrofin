-- expand: add the distributed-transcode generation columns to FerrofinTranscodeJobs.
--
-- 0073: the SQLite migration of this number says what the columns are for.
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "HashVersion" BIGINT NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "OutputKind" TEXT COLLATE "C" NOT NULL DEFAULT 'hls';
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "Encodes" BIGINT NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "SegmentContainer" TEXT COLLATE "C" NOT NULL DEFAULT 'ts';
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "SegmentExtension" TEXT COLLATE "C" NOT NULL DEFAULT '.ts';
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "ItemId" TEXT COLLATE "C" NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "MediaSourceId" TEXT COLLATE "C" NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "LiveStreamId" TEXT COLLATE "C" NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "ProcessId" BIGINT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "RunStartSegment" BIGINT NOT NULL DEFAULT 0;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "HandoffSegment" BIGINT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "InitPath" TEXT COLLATE "C" NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "Attempt" BIGINT NOT NULL DEFAULT 0;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "CreatedAtMs" BIGINT NOT NULL DEFAULT 0;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "UpdatedAtMs" BIGINT NOT NULL DEFAULT 0;
