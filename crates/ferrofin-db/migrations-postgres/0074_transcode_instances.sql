-- expand: record each pod's transcode capabilities for cluster placement.
--
-- 0074: the SQLite migration of this number says what the columns are for.
ALTER TABLE "FerrofinInstances" ADD COLUMN "Capabilities" TEXT COLLATE "C" NOT NULL DEFAULT '{}';
ALTER TABLE "FerrofinInstances" ADD COLUMN "MaxJobs" BIGINT NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinInstances" ADD COLUMN "MaxHwJobs" BIGINT NOT NULL DEFAULT 0;
