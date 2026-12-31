-- expand: add the distributed-transcode generation columns to FerrofinTranscodeJobs.
--
-- The DT design (docs/investigations/postgres-transcode-design.md, sections
-- 4.1, 5.2, 6.2) keys each job by its versioned output hash and gives every
-- acquisition a generation: a fence-qualified staging directory, a resume
-- cursor, and a fenced completed-segment marker. The new columns are additive
-- with defaults so rows written by the previous version stay valid; nothing is
-- backfilled.
--
-- Indexes for the new state/lease and updated-at lookups are deliberately not
-- added here: the HA migration model refuses CREATE INDEX on an existing table
-- (migration_lint, HA-13). The existing Owner and LeaseExpiresAt indexes serve
-- the placement load counts and expiry sweep.
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "HashVersion" INTEGER NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "OutputKind" TEXT NOT NULL DEFAULT 'hls';
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "Encodes" INTEGER NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "SegmentContainer" TEXT NOT NULL DEFAULT 'ts';
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "SegmentExtension" TEXT NOT NULL DEFAULT '.ts';
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "ItemId" TEXT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "MediaSourceId" TEXT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "LiveStreamId" TEXT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "ProcessId" INTEGER NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "RunStartSegment" INTEGER NOT NULL DEFAULT 0;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "HandoffSegment" INTEGER NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "InitPath" TEXT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "Attempt" INTEGER NOT NULL DEFAULT 0;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "CreatedAtMs" INTEGER NOT NULL DEFAULT 0;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "UpdatedAtMs" INTEGER NOT NULL DEFAULT 0;
